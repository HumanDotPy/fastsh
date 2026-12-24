//! Bounded persistent pool of authoritative read-only `git cat-file` workers and
//! worktree/HEAD metadata fast paths.
//!
//! Accelerates repeated pure read-only Git queries:
//! - `git rev-parse [--verify] [-q] [--short[=N]] <rev>`
//! - `git rev-parse --show-toplevel | --is-inside-work-tree | --abbrev-ref HEAD`
//! - `git branch --show-current` and `git symbolic-ref --short HEAD`
//! - `git log [-n N | -N] --oneline [--no-decorate] [--first-parent] [<rev>]`
//! - `git show <rev>:<path>` (blobs) and `git cat-file -p/-t/-s/-e <obj>`
//!
//! Reduces pure read-only Git latency from ~80-110 ms per Windows process spawn down to
//! ~0.3-2 ms per query without touching mutable operations.
//!
//! Safety & correctness guarantees:
//! - Always delegates to the real resolved `git.exe` binary.
//! - Keyed by `(canonical_git_exe, canonical_git_dir, WorkerKind)` so separate repos
//!   and linked worktrees (each with its own `.git/worktrees/<name>` gitdir) never share state.
//! - Evicts workers when `objects/pack` mtime changes, on idle TTL (10 min default,
//!   configurable via `FASTSH_GIT_POOL_TTL_SECS`), on LRU cap (6),
//!   or immediately before mutating Git commands (`gc`, `repack`, `prune`, `worktree`, etc.)
//!   so Windows packfiles/worktrees are never held open.
//! - Every worker process is attached to a `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` Job Object
//!   so no orphan `git.exe` can survive `fastsh` termination.
//! - Falls back transparently to normal `ManagedChild::spawn` on any unrecognized flag,
//!   non-blob object (e.g. `git show HEAD:dir`), missing/ambiguous ref, custom Git env var,
//!   or I/O error so exit codes and stderr stay 100% identical to Git.

mod profile;
pub(crate) use profile::configuration_policy;

use std::collections::{BinaryHeap, HashMap, HashSet};
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
use windows_sys::Win32::System::Threading::{WaitForSingleObject, DETACHED_PROCESS};

use crate::runner_win::{
    create_kill_on_close_job_pub, fast_dir_mtime_ns_wide, fast_stat_path, to_wide_null,
    ExternalResult, OwnedHandle,
};
use crate::session::Stream;
use crate::shell::OutputTap;

const MAX_POOLED_WORKERS: usize = 6;
const DEFAULT_WORKER_IDLE_TTL_SECS: u64 = 600;
const MAX_WORKER_IDLE_TTL_SECS: u64 = 3600;
const MAX_DRAIN_BLOB_BYTES: usize = 32 * 1024 * 1024;
const MAX_POOLED_LOG_COMMITS: usize = 64;
const MAX_COMMIT_OBJECT_BYTES: usize = 256 * 1024;
const WAIT_TIMEOUT_WIN32: u32 = 0x0000_0102;

fn worker_idle_ttl(env: &HashMap<OsString, OsString>) -> Duration {
    let raw = env
        .iter()
        .find(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case("FASTSH_GIT_POOL_TTL_SECS"))
        .map(|(_, v)| v.to_string_lossy().into_owned())
        .or_else(|| std::env::var("FASTSH_GIT_POOL_TTL_SECS").ok());
    let secs = raw
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_WORKER_IDLE_TTL_SECS)
        .min(MAX_WORKER_IDLE_TTL_SECS);
    Duration::from_secs(secs)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum WorkerKind {
    BatchCheck,
    Batch,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PoolKey {
    git_exe: PathBuf,
    git_dir: PathBuf,
    kind: WorkerKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReadOnlyGitQuery {
    RevParse { rev: String, short: Option<Option<usize>> },
    RevParseShowToplevel,
    RevParseIsInsideWorkTree,
    RevParseAbbrevRefHead,
    BranchShowCurrent,
    SymbolicRefShortHead,
    LogOneline { rev: String, limit: usize, first_parent: bool },
    ShowBlob { spec: String },
    CatFilePretty { obj: String },
    CatFileType { obj: String },
    CatFileSize { obj: String },
    CatFileExists { obj: String },
    LsFiles { nul_sep: bool },
    Status { flags: u32 },
    Diff { rev_a: String, rev_b: String, flags: u32 },
}

struct PooledWorker {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    pack_dir: PathBuf,
    pack_dir_wide: Vec<u16>,
    pack_mtime: Option<u128>,
    last_used: Instant,
}

impl PooledWorker {
    fn spawn(
        git_exe: &Path,
        git_dir: &Path,
        common_git_dir: &Path,
        kind: WorkerKind,
    ) -> Result<Self, String> {
        let flag = match kind {
            WorkerKind::BatchCheck => "--batch-check",
            WorkerKind::Batch => "--batch",
        };
        let pack_dir = common_git_dir.join("objects").join("pack");
        let pack_dir_wide = to_wide_null(pack_dir.as_os_str());
        let pack_mtime = fast_dir_mtime_ns_wide(&pack_dir_wide, &pack_dir);
        let git_dir_arg = strip_verbatim_prefix(git_dir);

        let mut cmd = Command::new(git_exe);
        cmd.arg("--git-dir")
            .arg(&git_dir_arg)
            .arg("cat-file")
            .arg(flag)
            .current_dir(std::env::temp_dir())
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_PAGER", "cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(DETACHED_PROCESS);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("git_pool spawn failed: {e}"))?;

        if let Some(job) = pool_job_object() {
            let raw = child.as_raw_handle() as HANDLE;
            let ok = unsafe { AssignProcessToJobObject(job.raw(), raw) };
            if ok == 0 {
                let _ = child.kill();
                let _ = child.wait();
                return Err("git_pool AssignProcessToJobObject failed".to_string());
            }
        }

        let stdin = child.stdin.take().ok_or("git_pool missing stdin")?;
        let stdout = child.stdout.take().ok_or("git_pool missing stdout")?;

        Ok(Self {
            child,
            stdin,
            stdout: BufReader::with_capacity(64 * 1024, stdout),
            pack_dir,
            pack_dir_wide,
            pack_mtime,
            last_used: Instant::now(),
        })
    }

    fn is_healthy_and_fresh(&self, idle_ttl: Duration) -> bool {
        if self.last_used.elapsed() > idle_ttl {
            return false;
        }
        let raw = self.child.as_raw_handle() as HANDLE;
        let wait = unsafe { WaitForSingleObject(raw, 0) };
        if wait != WAIT_TIMEOUT_WIN32 {
            return false;
        }
        fast_dir_mtime_ns_wide(&self.pack_dir_wide, &self.pack_dir) == self.pack_mtime
    }

    fn query_check(&mut self, spec: &str) -> Result<Option<(String, String, usize)>, String> {
        self.stdin
            .write_all(spec.as_bytes())
            .and_then(|_| self.stdin.write_all(b"\n"))
            .and_then(|_| self.stdin.flush())
            .map_err(|e| format!("git_pool write failed: {e}"))?;
        let mut line = String::new();
        let n = self
            .stdout
            .read_line(&mut line)
            .map_err(|e| format!("git_pool read failed: {e}"))?;
        if n == 0 {
            return Err("git_pool EOF".to_string());
        }
        self.last_used = Instant::now();
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() == 3 && parts[0].len() == 40 && parts[0].bytes().all(|b| b.is_ascii_hexdigit())
        {
            let size = parts[2]
                .parse::<usize>()
                .map_err(|_| format!("git_pool bad size: {trimmed}"))?;
            Ok(Some((parts[0].to_string(), parts[1].to_string(), size)))
        } else {
            Ok(None)
        }
    }

    fn query_blob(
        &mut self,
        spec: &str,
        max_pipe_bytes: usize,
    ) -> Result<Option<(Vec<u8>, usize)>, String> {
        self.stdin
            .write_all(spec.as_bytes())
            .and_then(|_| self.stdin.write_all(b"\n"))
            .and_then(|_| self.stdin.flush())
            .map_err(|e| format!("git_pool write failed: {e}"))?;
        let mut line = String::new();
        let n = self
            .stdout
            .read_line(&mut line)
            .map_err(|e| format!("git_pool read failed: {e}"))?;
        if n == 0 {
            return Err("git_pool EOF".to_string());
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() != 3
            || parts[0].len() != 40
            || !parts[0].bytes().all(|b| b.is_ascii_hexdigit())
        {
            self.last_used = Instant::now();
            return Ok(None);
        }
        let obj_type = parts[1];
        let size = parts[2]
            .parse::<usize>()
            .map_err(|_| format!("git_pool bad blob size: {trimmed}"))?;

        if size > MAX_DRAIN_BLOB_BYTES {
            // Too large to drain cleanly over persistent pipe; caller will discard worker & fallback.
            return Err("git_pool blob exceeds drain cap".to_string());
        }

        let keep = if obj_type == "blob" {
            size.min(max_pipe_bytes)
        } else {
            0
        };
        let mut out = vec![0u8; keep];
        if keep > 0 {
            self.stdout
                .read_exact(&mut out)
                .map_err(|e| format!("git_pool read body failed: {e}"))?;
        }
        let mut rem = size - keep;
        let mut discard = [0u8; 8192];
        while rem > 0 {
            let chunk = rem.min(discard.len());
            self.stdout
                .read_exact(&mut discard[..chunk])
                .map_err(|e| format!("git_pool drain body failed: {e}"))?;
            rem -= chunk;
        }
        // Consume trailing LF written by `git cat-file --batch`.
        let mut lf = [0u8; 1];
        self.stdout
            .read_exact(&mut lf)
            .map_err(|e| format!("git_pool trailing lf failed: {e}"))?;

        self.last_used = Instant::now();
        if obj_type != "blob" {
            return Ok(None);
        }
        Ok(Some((out, size.saturating_sub(keep))))
    }

    fn query_commit(&mut self, spec: &str) -> Result<Option<(String, Vec<u8>)>, String> {
        self.stdin
            .write_all(spec.as_bytes())
            .and_then(|_| self.stdin.write_all(b"\n"))
            .and_then(|_| self.stdin.flush())
            .map_err(|e| format!("git_pool write failed: {e}"))?;
        let mut line = String::new();
        let n = self
            .stdout
            .read_line(&mut line)
            .map_err(|e| format!("git_pool read failed: {e}"))?;
        if n == 0 {
            return Err("git_pool EOF".to_string());
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() != 3
            || parts[0].len() != 40
            || !parts[0].bytes().all(|b| b.is_ascii_hexdigit())
        {
            self.last_used = Instant::now();
            return Ok(None);
        }
        let oid = parts[0].to_string();
        let obj_type = parts[1];
        let size = parts[2]
            .parse::<usize>()
            .map_err(|_| format!("git_pool bad commit size: {trimmed}"))?;
        if size > MAX_DRAIN_BLOB_BYTES {
            return Err("git_pool commit exceeds drain cap".to_string());
        }
        let keep = if obj_type == "commit" && size <= MAX_COMMIT_OBJECT_BYTES {
            size
        } else {
            0
        };
        let mut out = vec![0u8; keep];
        if keep > 0 {
            self.stdout
                .read_exact(&mut out)
                .map_err(|e| format!("git_pool read commit failed: {e}"))?;
        }
        let mut rem = size - keep;
        let mut discard = [0u8; 8192];
        while rem > 0 {
            let chunk = rem.min(discard.len());
            self.stdout
                .read_exact(&mut discard[..chunk])
                .map_err(|e| format!("git_pool drain commit failed: {e}"))?;
            rem -= chunk;
        }
        let mut lf = [0u8; 1];
        self.stdout
            .read_exact(&mut lf)
            .map_err(|e| format!("git_pool trailing lf failed: {e}"))?;
        self.last_used = Instant::now();
        if obj_type != "commit" || size > MAX_COMMIT_OBJECT_BYTES {
            return Ok(None);
        }
        Ok(Some((oid, out)))
    }
}

impl Drop for PooledWorker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct PoolEntry {
    worker: Arc<Mutex<Option<PooledWorker>>>,
    common_git_dir: PathBuf,
    last_touched: Instant,
}

struct GitWorkerPool {
    entries: Mutex<HashMap<PoolKey, PoolEntry>>,
}

impl GitWorkerPool {
    fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn get_or_create_slot(
        &self,
        key: PoolKey,
        common_git_dir: PathBuf,
        idle_ttl: Duration,
    ) -> Arc<Mutex<Option<PooledWorker>>> {
        let mut guard = self.entries.lock();
        let now = Instant::now();
        // Opportunistically evict expired entries.
        guard.retain(|_, e| now.duration_since(e.last_touched) <= idle_ttl);
        if let Some(entry) = guard.get_mut(&key) {
            entry.last_touched = now;
            return entry.worker.clone();
        }
        if guard.len() >= MAX_POOLED_WORKERS {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, e)| e.last_touched)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        let slot = Arc::new(Mutex::new(None));
        guard.insert(
            key,
            PoolEntry {
                worker: slot.clone(),
                common_git_dir,
                last_touched: now,
            },
        );
        slot
    }

    fn evict_repo(&self, git_dir: &Path, common_git_dir: &Path) {
        let mut guard = self.entries.lock();
        guard.retain(|k, e| k.git_dir != git_dir && e.common_git_dir != common_git_dir);
    }

    #[cfg(test)]
    fn clear_all(&self) {
        self.entries.lock().clear();
    }
}

fn global_pool() -> &'static GitWorkerPool {
    static POOL: OnceLock<GitWorkerPool> = OnceLock::new();
    POOL.get_or_init(GitWorkerPool::new)
}

fn pool_job_object() -> Option<&'static OwnedHandle> {
    static JOB: OnceLock<Option<OwnedHandle>> = OnceLock::new();
    JOB.get_or_init(|| create_kill_on_close_job_pub().ok())
        .as_ref()
}

fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

const MAX_GIT_CONFIG_COUNT_INSPECT: usize = 256;

/// Typed acceleration decision shared by inline fast-git, pooled/Blood dispatch, and `fastsh doctor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GitAccelDecision {
    Allow { benign_injected_config_count: usize },
    Bypass(GitAccelBypassReason),
}

/// Why local read-only Git acceleration (`fastsh_blood.dll` + `git_pool`) is bypassed in a given
/// environment or for a specific query. Every variant is credential-safe (never includes config
/// values or subsection URLs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GitAccelBypassReason {
    PoolDisabledByEnv,
    SensitiveGitEnvVar(String),
    MalformedGitConfigCount,
    NonBenignGitConfigKey(String),
    ScopedGitConfigKey { key: String, scope: &'static str },
    MalformedGitConfigParameters,
    NonBenignGitConfigParameter(String),
    ScopedGitConfigParameter { key: String, scope: &'static str },
    GitExecutableNotFound,
    GitExecutableUnsupported { path: PathBuf, reason: &'static str },
}

impl GitAccelBypassReason {
    /// Human-readable, credential-safe summary for `fastsh doctor`.
    pub(crate) fn summary(&self) -> String {
        match self {
            Self::PoolDisabledByEnv => "disabled via FASTSH_NO_GIT_POOL=1".to_string(),
            Self::SensitiveGitEnvVar(var) => {
                format!("sensitive Git env var set ({var}) — fail-closed fallback to git.exe")
            }
            Self::MalformedGitConfigCount => {
                "malformed or incomplete GIT_CONFIG_COUNT/KEY/VALUE env — fail-closed fallback to git.exe"
                    .to_string()
            }
            Self::NonBenignGitConfigKey(key) => {
                format!("unproven or global-impact GIT_CONFIG key ({key}) — fail-closed fallback to git.exe")
            }
            Self::ScopedGitConfigKey { key, scope } => {
                format!("scoped GIT_CONFIG key ({key}) bypasses {scope} queries (other read-only queries still accelerate)")
            }
            Self::MalformedGitConfigParameters => {
                "malformed GIT_CONFIG_PARAMETERS env — fail-closed fallback to git.exe".to_string()
            }
            Self::NonBenignGitConfigParameter(key) => format!(
                "unproven or global-impact GIT_CONFIG_PARAMETERS key ({key}) — fail-closed fallback to git.exe"
            ),
            Self::ScopedGitConfigParameter { key, scope } => format!(
                "scoped GIT_CONFIG_PARAMETERS key ({key}) bypasses {scope} queries (other read-only queries still accelerate)"
            ),
            Self::GitExecutableNotFound => "git.exe not found on PATH".to_string(),
            Self::GitExecutableUnsupported { reason, .. } => {
                format!("git executable rejected ({reason}) — fallback to git.exe")
            }
        }
    }

    /// Stable, path-free diagnostic code for `fastsh doctor --json` (omits personal paths).
    pub(crate) fn json_reason(&self) -> String {
        match self {
            Self::PoolDisabledByEnv => "disabled_by_env:FASTSH_NO_GIT_POOL".to_string(),
            Self::SensitiveGitEnvVar(var) => format!("sensitive_git_env:{var}"),
            Self::MalformedGitConfigCount => "malformed_git_config_count".to_string(),
            Self::NonBenignGitConfigKey(key) => format!("non_benign_git_config_key:{key}"),
            Self::ScopedGitConfigKey { key, scope } => {
                format!("scoped_git_config_key:{key}:{scope}")
            }
            Self::MalformedGitConfigParameters => "malformed_git_config_parameters".to_string(),
            Self::NonBenignGitConfigParameter(key) => {
                format!("non_benign_git_config_parameter:{key}")
            }
            Self::ScopedGitConfigParameter { key, scope } => {
                format!("scoped_git_config_parameter:{key}:{scope}")
            }
            Self::GitExecutableNotFound => "git_executable_not_found".to_string(),
            Self::GitExecutableUnsupported { reason, .. } => {
                format!("git_executable_unsupported:{reason}")
            }
        }
    }

    /// True when the environment only injects a known operation-scoped config (e.g. `diff.renames`),
    /// meaning unrelated local read-only operations still accelerate.
    pub(crate) fn is_partial_scope(&self) -> bool {
        matches!(
            self,
            Self::ScopedGitConfigKey { .. } | Self::ScopedGitConfigParameter { .. }
        )
    }
}

/// Snapshot of real-world Git acceleration readiness for `fastsh doctor`.
#[derive(Debug, Clone)]
pub(crate) struct GitAccelDiagnostic {
    pub(crate) blood_status: crate::blood_accel::BloodStatus,
    pub(crate) git_pool_ready: bool,
    pub(crate) blood_git_ready: bool,
    pub(crate) benign_injected_config_count: usize,
    pub(crate) resolved_git: Option<PathBuf>,
    pub(crate) bypass_reason: Option<GitAccelBypassReason>,
}

/// Parses a Git config key according to `git-config(1)` (`config.c::git_config_parse_key`):
/// `section[.subsection].variable`, where:
/// - `section` is non-empty ASCII `[A-Za-z0-9-]`
/// - `variable` is non-empty ASCII `[A-Za-z][A-Za-z0-9-]*`
/// - optional `subsection` (when two or more dots exist) is non-empty with no `\r`, `\n`, `\0`.
fn parse_git_config_key(raw: &str) -> Option<(&str, Option<&str>, &str)> {
    let first_dot = raw.find('.')?;
    let last_dot = raw.rfind('.')?;
    let section = &raw[..first_dot];
    let var = &raw[last_dot + 1..];
    if section.is_empty()
        || !section
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    let mut var_bytes = var.bytes();
    let first_var = var_bytes.next()?;
    if !first_var.is_ascii_alphabetic()
        || !var_bytes.all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    let subsection = if first_dot == last_dot {
        None
    } else {
        let sub = &raw[first_dot + 1..last_dot];
        if sub.is_empty() || sub.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0')) {
            return None;
        }
        Some(sub)
    };
    Some((section, subsection, var))
}

/// Redacts any subsection (which may embed URLs, usernames, or tokens such as
/// `http.https://x-access-token:ghs_...@github.com/.extraHeader`) and invalid raw keys so
/// diagnostics never leak credentials.
pub(crate) fn sanitize_git_config_key(raw: &str) -> String {
    match parse_git_config_key(raw) {
        Some((sec, None, var)) => {
            format!("{}.{}", sec.to_ascii_lowercase(), var.to_ascii_lowercase())
        }
        Some((sec, Some(_), var)) => format!(
            "{}.<redacted>.{}",
            sec.to_ascii_lowercase(),
            var.to_ascii_lowercase()
        ),
        None => "<invalid-key>".to_string(),
    }
}

/// Explicit per-key semantic classification for fail-closed Git acceleration decisions.
/// Unknown keys ALWAYS classify as `GlobalVeto`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitConfigKeyEffect {
    /// Explicitly proven remote-auth / HTTP-transport / URL-rewrite / interactive key with zero
    /// effect on any local read-only query accelerated by `fastsh`.
    AlwaysBenign,
    /// Explicitly proven non-TTY piped no-op (`core.pager=cat`, `color.*=false|never|auto`).
    BenignNonTty,
    /// Known local config affecting `diff` and `status` only.
    AffectsDiffAndStatus,
    /// Known local config affecting `status` only.
    AffectsStatusOnly,
    /// Known local config affecting `log` only.
    AffectsLogOnly,
    /// Known local config affecting implicit short hash length (`rev-parse --short`, `log --oneline`).
    AffectsShortAbbrevOnly,
    /// Unknown key or global/repo/worktree/encoding/security key: always veto acceleration.
    GlobalVeto,
}

impl GitConfigKeyEffect {
    fn scope_label(self) -> &'static str {
        match self {
            Self::AffectsDiffAndStatus => "diff/status",
            Self::AffectsStatusOnly => "status",
            Self::AffectsLogOnly => "log",
            Self::AffectsShortAbbrevOnly => "short-abbrev",
            Self::AlwaysBenign | Self::BenignNonTty | Self::GlobalVeto => "all",
        }
    }

    fn blocks_query(self, query: &ReadOnlyGitQuery) -> bool {
        match self {
            Self::AlwaysBenign | Self::BenignNonTty => false,
            Self::GlobalVeto => true,
            Self::AffectsDiffAndStatus => {
                matches!(query, ReadOnlyGitQuery::Diff { .. } | ReadOnlyGitQuery::Status { .. })
            }
            Self::AffectsStatusOnly => matches!(query, ReadOnlyGitQuery::Status { .. }),
            Self::AffectsLogOnly => matches!(query, ReadOnlyGitQuery::LogOneline { .. }),
            Self::AffectsShortAbbrevOnly => matches!(
                query,
                ReadOnlyGitQuery::RevParse { short: Some(None), .. }
                    | ReadOnlyGitQuery::LogOneline { .. }
            ),
        }
    }
}

/// Classifies a single Git config `(raw_key, raw_val)` against an explicit allowlist of proven
/// keys (never blanket section wildcards). Unknown keys always return `GlobalVeto`.
fn classify_git_config_key(raw_key: &str, raw_val: Option<&str>) -> GitConfigKeyEffect {
    let Some((section, subsection, var)) = parse_git_config_key(raw_key) else {
        return GitConfigKeyEffect::GlobalVeto;
    };
    let sec = section.to_ascii_lowercase();
    let var_lc = var.to_ascii_lowercase();
    match sec.as_str() {
        // Explicit `git-config(1)` & Git Credential Manager `credential.*` / `credential.<url>.*` keys.
        "credential" => {
            if matches!(
                var_lc.as_str(),
                "helper"
                    | "username"
                    | "usehttppath"
                    | "interactive"
                    | "modalprompt"
                    | "protectprotocol"
                    | "authority"
                    | "provider"
                    | "credentialstore"
                    | "guiprompt"
                    | "cacheoptions"
                    | "namespace"
                    | "msauthflow"
                    | "azreposcredentialtype"
                    | "githubauthmodes"
            ) {
                GitConfigKeyEffect::AlwaysBenign
            } else {
                GitConfigKeyEffect::GlobalVeto
            }
        }
        // Explicit `git-config(1)` `http.*` / `http.<url>.*` transport keys.
        "http" => {
            if matches!(
                var_lc.as_str(),
                "extraheader"
                    | "emptyauth"
                    | "proxy"
                    | "proxyauthmethod"
                    | "proxysslcert"
                    | "proxysslkey"
                    | "proxysslcainfo"
                    | "proxysslcertpasswordprotected"
                    | "cookiefile"
                    | "savecookies"
                    | "version"
                    | "sslversion"
                    | "sslverify"
                    | "sslcert"
                    | "sslkey"
                    | "sslcertpasswordprotected"
                    | "sslcainfo"
                    | "sslcapath"
                    | "sslbackend"
                    | "sslcipherlist"
                    | "ssltry"
                    | "schannelcheckrevoke"
                    | "schannelusecacerts"
                    | "postbuffer"
                    | "lowspeedlimit"
                    | "lowspeedtime"
                    | "maxrequests"
                    | "minsessions"
                    | "useragent"
                    | "followredirects"
                    | "delegation"
                    | "proactiveauth"
                    | "curloptresolve"
                    | "pinnedpubkey"
            ) {
                GitConfigKeyEffect::AlwaysBenign
            } else {
                GitConfigKeyEffect::GlobalVeto
            }
        }
        // Explicit `https.proxy` / `https.<url>.proxy`.
        "https" => {
            if var_lc == "proxy" {
                GitConfigKeyEffect::AlwaysBenign
            } else {
                GitConfigKeyEffect::GlobalVeto
            }
        }
        // Explicit `url.<base>.insteadOf` / `pushInsteadOf` (subsection required).
        "url" => {
            if subsection.is_some() && matches!(var_lc.as_str(), "insteadof" | "pushinsteadof") {
                GitConfigKeyEffect::AlwaysBenign
            } else {
                GitConfigKeyEffect::GlobalVeto
            }
        }
        // Explicit `protocol.version` (no subsection) and `protocol.[<name>.]allow`.
        "protocol" => {
            if (subsection.is_none() && var_lc == "version") || var_lc == "allow" {
                GitConfigKeyEffect::AlwaysBenign
            } else {
                GitConfigKeyEffect::GlobalVeto
            }
        }
        // Explicit `core.*` keys (no subsection): transport/interactive only, or scoped `abbrev`.
        "core" if subsection.is_none() => match var_lc.as_str() {
            "askpass" | "sshcommand" | "editor" => GitConfigKeyEffect::AlwaysBenign,
            "pager" => {
                if raw_val.is_some_and(|v| v.trim().eq_ignore_ascii_case("cat")) {
                    GitConfigKeyEffect::BenignNonTty
                } else {
                    GitConfigKeyEffect::GlobalVeto
                }
            }
            "abbrev" => GitConfigKeyEffect::AffectsShortAbbrevOnly,
            _ => GitConfigKeyEffect::GlobalVeto,
        },
        // Explicit non-TTY `color.*` keys (no subsection): only `false|never|auto` are no-ops.
        "color" if subsection.is_none() => {
            if matches!(var_lc.as_str(), "ui" | "status" | "diff" | "branch")
                && raw_val.is_some_and(|v| {
                    matches!(
                        v.trim().to_ascii_lowercase().as_str(),
                        "false" | "never" | "auto"
                    )
                })
            {
                GitConfigKeyEffect::BenignNonTty
            } else {
                GitConfigKeyEffect::GlobalVeto
            }
        }
        // Scoped local-operation keys (no subsection): never veto unrelated queries like `branch --show-current`.
        "diff" if subsection.is_none() => {
            if matches!(
                var_lc.as_str(),
                "renames"
                    | "algorithm"
                    | "noprefix"
                    | "colormoved"
                    | "statgraphwidth"
                    | "statwidth"
                    | "statnamewidth"
            ) {
                GitConfigKeyEffect::AffectsDiffAndStatus
            } else {
                GitConfigKeyEffect::GlobalVeto
            }
        }
        "status" if subsection.is_none() => {
            if matches!(
                var_lc.as_str(),
                "showuntrackedfiles" | "branch" | "short" | "aheadbehind" | "relativepaths"
            ) {
                GitConfigKeyEffect::AffectsStatusOnly
            } else {
                GitConfigKeyEffect::GlobalVeto
            }
        }
        "log" if subsection.is_none() => {
            if matches!(var_lc.as_str(), "decorate" | "abbrevcommit") {
                GitConfigKeyEffect::AffectsLogOnly
            } else {
                GitConfigKeyEffect::GlobalVeto
            }
        }
        _ => GitConfigKeyEffect::GlobalVeto,
    }
}

/// Case-insensitive lookup in `env`, returning `Err(())` if multiple keys collide under ASCII
/// case folding (fail-closed against ambiguous Windows env maps).
fn lookup_env_unique_ci<'a>(
    env: &'a HashMap<OsString, OsString>,
    target: &str,
) -> Result<Option<&'a OsString>, ()> {
    let mut found: Option<&'a OsString> = None;
    for (k, v) in env {
        if k.to_string_lossy().eq_ignore_ascii_case(target) {
            if found.is_some() {
                return Err(());
            }
            found = Some(v);
        }
    }
    Ok(found)
}

/// Decodes one Git `sq_quote_buf` single-quoted token starting at `raw[i] == '\''`.
/// Handles Git's `'\''` (literal `'`) and `'\!'` (literal `!`) escape sequences per `quote.c`.
/// Returns `Ok((decoded, next_index))` or `Err(())` on any malformed quote/escape or NUL byte.
fn parse_git_sq_token(raw: &str, start: usize) -> Result<(String, usize), ()> {
    let bytes = raw.as_bytes();
    if bytes.get(start) != Some(&b'\'') {
        return Err(());
    }
    let mut i = start + 1;
    let mut out = String::new();
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            if bytes[i..].starts_with(b"'\\''") {
                out.push('\'');
                i += 4;
                continue;
            }
            if bytes[i..].starts_with(b"'\\!'") {
                out.push('!');
                i += 4;
                continue;
            }
            return Ok((out, i + 1));
        }
        let ch = raw[i..].chars().next().ok_or(())?;
        if ch == '\0' {
            return Err(());
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    Err(())
}

/// Parses Git's `GIT_CONFIG_PARAMETERS` supporting BOTH modern Git 2.31+ separate quoting
/// (`'key'='val'`, `'key'=`) AND legacy single-token quoting (`'key=val'`, `'key'`).
/// Returns `Ok(Vec<(key, Option<val>)>)` or `Err(MalformedGitConfigParameters)`.
fn parse_git_config_parameters(
    raw: &str,
) -> Result<Vec<(String, Option<String>)>, GitAccelBypassReason> {
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    let mut out = Vec::new();
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let (tok1, next_i) = parse_git_sq_token(raw, i)
            .map_err(|_| GitAccelBypassReason::MalformedGitConfigParameters)?;
        i = next_i;
        if bytes.get(i) == Some(&b'=') {
            // Modern Git 2.31+ form: `'key'='value'` or implicit boolean `'key'=`.
            i += 1;
            if i >= bytes.len() || bytes[i].is_ascii_whitespace() {
                out.push((tok1, None));
            } else if bytes[i] == b'\'' {
                let (val, after_val) = parse_git_sq_token(raw, i)
                    .map_err(|_| GitAccelBypassReason::MalformedGitConfigParameters)?;
                i = after_val;
                if i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    return Err(GitAccelBypassReason::MalformedGitConfigParameters);
                }
                out.push((tok1, Some(val)));
            } else {
                return Err(GitAccelBypassReason::MalformedGitConfigParameters);
            }
        } else if i >= bytes.len() || bytes[i].is_ascii_whitespace() {
            // Legacy Git form: `'key=value'` or bare `'key'`.
            if let Some((k, v)) = tok1.split_once('=') {
                out.push((k.to_string(), Some(v.to_string())));
            } else {
                out.push((tok1, None));
            }
        } else {
            return Err(GitAccelBypassReason::MalformedGitConfigParameters);
        }
        if out.len() > MAX_GIT_CONFIG_COUNT_INSPECT {
            return Err(GitAccelBypassReason::MalformedGitConfigParameters);
        }
    }
    Ok(out)
}

/// Evaluates whether local read-only Git acceleration is permitted for `env` and an optional
/// parsed `query` (`None` evaluates full-suite readiness across all accelerated operations for
/// `fastsh doctor`). Shared by inline fast-git, pooled/Blood dispatch, and `fastsh doctor`.
fn evaluate_git_acceleration(
    env: &HashMap<OsString, OsString>,
    query: Option<&ReadOnlyGitQuery>,
) -> GitAccelDecision {
    if is_pool_disabled(env) {
        return GitAccelDecision::Bypass(GitAccelBypassReason::PoolDisabledByEnv);
    }

    const ALWAYS_SENSITIVE_KEYS: &[&str] = &[
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_NAMESPACE",
        "GIT_REPLACE_REF_BASE",
        "GIT_NO_REPLACE_OBJECTS",
        "GIT_SHALLOW_FILE",
        "GIT_GRAFT_FILE",
        "GIT_CONFIG",
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
        "GIT_CONFIG_NOSYSTEM",
    ];
    for k in env.keys() {
        let s = k.to_string_lossy();
        if let Some(matched) = ALWAYS_SENSITIVE_KEYS
            .iter()
            .find(|sk| s.eq_ignore_ascii_case(sk))
        {
            return GitAccelDecision::Bypass(GitAccelBypassReason::SensitiveGitEnvVar(
                (*matched).to_string(),
            ));
        }
    }

    let mut benign_count = 0usize;
    let mut first_scoped_bypass: Option<GitAccelBypassReason> = None;

    // 1. `GIT_CONFIG_COUNT` + `GIT_CONFIG_KEY_<i>` + `GIT_CONFIG_VALUE_<i>`
    let count_raw_opt = match lookup_env_unique_ci(env, "GIT_CONFIG_COUNT") {
        Ok(v) => v,
        Err(()) => return GitAccelDecision::Bypass(GitAccelBypassReason::MalformedGitConfigCount),
    };
    if let Some(count_os) = count_raw_opt {
        let Some(count_str) = count_os.to_str() else {
            return GitAccelDecision::Bypass(GitAccelBypassReason::MalformedGitConfigCount);
        };
        if count_str.is_empty() || !count_str.bytes().all(|b| b.is_ascii_digit()) {
            return GitAccelDecision::Bypass(GitAccelBypassReason::MalformedGitConfigCount);
        }
        let Ok(count) = count_str.parse::<usize>() else {
            return GitAccelDecision::Bypass(GitAccelBypassReason::MalformedGitConfigCount);
        };
        if count > MAX_GIT_CONFIG_COUNT_INSPECT {
            return GitAccelDecision::Bypass(GitAccelBypassReason::MalformedGitConfigCount);
        }
        for idx in 0..count {
            let key_var = format!("GIT_CONFIG_KEY_{idx}");
            let val_var = format!("GIT_CONFIG_VALUE_{idx}");
            let Ok(Some(key_os)) = lookup_env_unique_ci(env, &key_var) else {
                return GitAccelDecision::Bypass(GitAccelBypassReason::MalformedGitConfigCount);
            };
            let Ok(Some(val_os)) = lookup_env_unique_ci(env, &val_var) else {
                return GitAccelDecision::Bypass(GitAccelBypassReason::MalformedGitConfigCount);
            };
            let (Some(key_str), Some(val_str)) = (key_os.to_str(), val_os.to_str()) else {
                return GitAccelDecision::Bypass(GitAccelBypassReason::MalformedGitConfigCount);
            };
            if key_str.contains('\0') || val_str.contains('\0') {
                return GitAccelDecision::Bypass(GitAccelBypassReason::MalformedGitConfigCount);
            }
            let effect = classify_git_config_key(key_str, Some(val_str));
            match effect {
                GitConfigKeyEffect::AlwaysBenign | GitConfigKeyEffect::BenignNonTty => {
                    benign_count += 1;
                }
                GitConfigKeyEffect::GlobalVeto => {
                    return GitAccelDecision::Bypass(GitAccelBypassReason::NonBenignGitConfigKey(
                        sanitize_git_config_key(key_str),
                    ));
                }
                scoped => match query {
                    Some(q) if scoped.blocks_query(q) => {
                        return GitAccelDecision::Bypass(GitAccelBypassReason::ScopedGitConfigKey {
                            key: sanitize_git_config_key(key_str),
                            scope: scoped.scope_label(),
                        });
                    }
                    Some(_) => {
                        benign_count += 1;
                    }
                    None => {
                        if first_scoped_bypass.is_none() {
                            first_scoped_bypass = Some(GitAccelBypassReason::ScopedGitConfigKey {
                                key: sanitize_git_config_key(key_str),
                                scope: scoped.scope_label(),
                            });
                        }
                    }
                },
            }
        }
    }

    // 2. `GIT_CONFIG_PARAMETERS`
    let params_opt = match lookup_env_unique_ci(env, "GIT_CONFIG_PARAMETERS") {
        Ok(v) => v,
        Err(()) => {
            return GitAccelDecision::Bypass(GitAccelBypassReason::MalformedGitConfigParameters);
        }
    };
    if let Some(params_os) = params_opt {
        let Some(params_str) = params_os.to_str() else {
            return GitAccelDecision::Bypass(GitAccelBypassReason::MalformedGitConfigParameters);
        };
        let parsed_params = match parse_git_config_parameters(params_str) {
            Ok(p) => p,
            Err(reason) => return GitAccelDecision::Bypass(reason),
        };
        for (key_str, val_opt) in parsed_params {
            let effect = classify_git_config_key(&key_str, val_opt.as_deref());
            match effect {
                GitConfigKeyEffect::AlwaysBenign | GitConfigKeyEffect::BenignNonTty => {
                    benign_count += 1;
                }
                GitConfigKeyEffect::GlobalVeto => {
                    return GitAccelDecision::Bypass(
                        GitAccelBypassReason::NonBenignGitConfigParameter(sanitize_git_config_key(
                            &key_str,
                        )),
                    );
                }
                scoped => match query {
                    Some(q) if scoped.blocks_query(q) => {
                        return GitAccelDecision::Bypass(
                            GitAccelBypassReason::ScopedGitConfigParameter {
                                key: sanitize_git_config_key(&key_str),
                                scope: scoped.scope_label(),
                            },
                        );
                    }
                    Some(_) => {
                        benign_count += 1;
                    }
                    None => {
                        if first_scoped_bypass.is_none() {
                            first_scoped_bypass =
                                Some(GitAccelBypassReason::ScopedGitConfigParameter {
                                    key: sanitize_git_config_key(&key_str),
                                    scope: scoped.scope_label(),
                                });
                        }
                    }
                },
            }
        }
    }

    if let Some(scoped_reason) = first_scoped_bypass {
        return GitAccelDecision::Bypass(scoped_reason);
    }
    GitAccelDecision::Allow {
        benign_injected_config_count: benign_count,
    }
}

/// Evaluates a single CLI `git -c <spec>` flag against the same explicit key classifier.
fn classify_cli_dash_c(spec: &str) -> GitConfigKeyEffect {
    match spec.split_once('=') {
        Some((k, v)) => classify_git_config_key(k, Some(v)),
        None => classify_git_config_key(spec, None),
    }
}

/// Diagnoses whether local read-only Git acceleration (Blood + `git_pool`) is actually usable
/// in `env` at `cwd`, returning credential-safe bypass reasons for `fastsh doctor`.
pub(crate) fn diagnose_git_acceleration(
    cwd: &Path,
    env: &HashMap<OsString, OsString>,
) -> GitAccelDiagnostic {
    let blood_status = crate::blood_accel::status_detail();
    let blood_loaded = matches!(blood_status, crate::blood_accel::BloodStatus::Active { .. });

    let resolved_git = crate::runner_win::resolve_executable(std::ffi::OsStr::new("git"), cwd, env)
        .ok()
        .map(|p| strip_verbatim_prefix(&p));

    let env_decision = evaluate_git_acceleration(env, None);
    let (benign_injected_config_count, scoped_reason) = match env_decision {
        GitAccelDecision::Allow {
            benign_injected_config_count,
        } => (benign_injected_config_count, None),
        GitAccelDecision::Bypass(reason) if reason.is_partial_scope() => (0, Some(reason)),
        GitAccelDecision::Bypass(reason) => {
            return GitAccelDiagnostic {
                blood_status,
                git_pool_ready: false,
                blood_git_ready: false,
                benign_injected_config_count: 0,
                resolved_git,
                bypass_reason: Some(reason),
            };
        }
    };

    let Some(ref git_path) = resolved_git else {
        return GitAccelDiagnostic {
            blood_status,
            git_pool_ready: false,
            blood_git_ready: false,
            benign_injected_config_count,
            resolved_git: None,
            bypass_reason: Some(GitAccelBypassReason::GitExecutableNotFound),
        };
    };

    if cached_canonical_git_exe(git_path).is_none() {
        let reason = if git_path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("cmd"))
        {
            "Git cmd wrapper not unwrapped (check FASTSH_NO_SHIM_UNWRAP)"
        } else if fast_stat_path(git_path).is_some_and(|(len, _, is_dir)| !is_dir && len <= 256 * 1024)
        {
            "small wrapper/shim <= 256 KB not unwrapped"
        } else {
            "not a standard git.exe binary"
        };
        let unsupported_path = git_path.clone();
        return GitAccelDiagnostic {
            blood_status,
            git_pool_ready: false,
            blood_git_ready: false,
            benign_injected_config_count,
            resolved_git,
            bypass_reason: Some(GitAccelBypassReason::GitExecutableUnsupported {
                path: unsupported_path,
                reason,
            }),
        };
    }

    GitAccelDiagnostic {
        blood_status,
        git_pool_ready: true,
        blood_git_ready: blood_loaded,
        benign_injected_config_count,
        resolved_git,
        bypass_reason: scoped_reason,
    }
}

fn is_pool_disabled(env: &HashMap<OsString, OsString>) -> bool {
    env.iter().any(|(k, v)| {
        k.to_string_lossy().eq_ignore_ascii_case("FASTSH_NO_GIT_POOL")
            && matches!(v.to_string_lossy().trim(), "1" | "true" | "TRUE" | "yes")
    })
}

fn cached_canonical_git_exe(program: &Path) -> Option<PathBuf> {
    type ExeCache = HashMap<PathBuf, (u64, Option<u128>, PathBuf)>;
    static CACHE: OnceLock<RwLock<ExeCache>> = OnceLock::new();
    let is_git = program
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("git.exe"));
    if !is_git {
        return None;
    }
    let in_cmd_wrapper = program
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("cmd"));
    if in_cmd_wrapper {
        return None;
    }
    let (len, mt, is_dir) = fast_stat_path(program)?;
    if is_dir || len <= 256 * 1024 {
        return None;
    }
    let cache = CACHE.get_or_init(|| RwLock::new(HashMap::new()));
    {
        let guard = cache.read();
        if let Some((c_len, c_mt, canon)) = guard.get(program) {
            if *c_len == len && *c_mt == mt {
                return Some(canon.clone());
            }
        }
    }
    let canon = std::fs::canonicalize(program).unwrap_or_else(|_| program.to_path_buf());
    let mut guard = cache.write();
    if guard.len() >= 32 {
        guard.clear();
    }
    guard.insert(program.to_path_buf(), (len, mt, canon.clone()));
    Some(canon)
}

#[cfg(test)]
fn is_real_git_binary(program: &Path) -> bool {
    cached_canonical_git_exe(program).is_some()
}

#[derive(Debug, Clone)]
pub(crate) struct GitRepoDirs {
    pub(crate) config_generation: u64,
    pub(crate) config_sig: Option<Option<(u64, Option<u128>)>>,
    pub(crate) worktree_root: PathBuf,
    pub(crate) git_dir: PathBuf,
    pub(crate) common_git_dir: PathBuf,
}

/// Resolves `(worktree_root, canonical_git_dir, canonical_common_git_dir)` for `start_dir`,
/// supporting both normal `.git/` directories and linked worktree `.git` pointer files.
/// Returns `None` if `start_dir` is inside a `.git` metadata directory or outside any repo.
pub(crate) fn discover_git_repo(start_dir: &Path) -> Option<GitRepoDirs> {
    type GitDirCache = HashMap<PathBuf, (u64, Option<u128>, bool, GitRepoDirs)>;
    static CACHE: OnceLock<RwLock<GitDirCache>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(HashMap::new()));

    let mut cur = start_dir.to_path_buf();
    // Guard: if any path component of start_dir is literally ".git", fall back to git.exe.
    if cur
        .components()
        .any(|c| c.as_os_str().eq_ignore_ascii_case(".git"))
    {
        return None;
    }

    loop {
        let dot_git = cur.join(".git");
        if let Some((len, mt, is_dir)) = fast_stat_path(&dot_git) {
            {
                let guard = cache.read();
                if let Some((c_len, c_mt, c_dir, dirs)) = guard.get(&dot_git) {
                    if *c_len == len && *c_mt == mt && *c_dir == is_dir {
                        return Some(dirs.clone());
                    }
                }
            }
            let worktree_root = std::fs::canonicalize(&cur).ok()?;
            let (git_dir, common_git_dir) = if is_dir {
                let canon = std::fs::canonicalize(&dot_git).ok()?;
                (canon.clone(), canon)
            } else {
                let text = std::fs::read_to_string(&dot_git).ok()?;
                let first = text.lines().next()?.trim();
                let target = first.strip_prefix("gitdir:")?.trim();
                let target_path = if Path::new(target).is_absolute() {
                    PathBuf::from(target)
                } else {
                    cur.join(target)
                };
                let git_dir = std::fs::canonicalize(&target_path).ok()?;
                let commondir_file = git_dir.join("commondir");
                let common_dir = if let Ok(rel) = std::fs::read_to_string(&commondir_file) {
                    let rel_t = rel.trim();
                    let p = if Path::new(rel_t).is_absolute() {
                        PathBuf::from(rel_t)
                    } else {
                        git_dir.join(rel_t)
                    };
                    std::fs::canonicalize(&p).unwrap_or_else(|_| git_dir.clone())
                } else {
                    git_dir.clone()
                };
                (git_dir, common_dir)
            };
            let resolved = GitRepoDirs {
                config_generation: 0,
                config_sig: None,
                worktree_root,
                git_dir,
                common_git_dir,
            };
            let mut guard = cache.write();
            if guard.len() >= 64 {
                guard.clear();
            }
            guard.insert(dot_git, (len, mt, is_dir, resolved.clone()));
            return Some(resolved);
        }
        if !cur.pop() {
            return None;
        }
    }
}

pub(crate) fn discover_git_dirs(start_dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let r = discover_git_repo(start_dir)?;
    Some((r.git_dir, r.common_git_dir))
}

#[derive(Debug, Clone)]
enum HeadState {
    Branch(String),
    Detached,
}

fn read_head_state(git_dir: &Path) -> Option<HeadState> {
    let text = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("ref: refs/heads/") {
        if !rest.is_empty() && !rest.contains(['\r', '\n', '\0']) {
            return Some(HeadState::Branch(rest.to_string()));
        }
        return None;
    }
    if trimmed.len() == 40 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(HeadState::Detached);
    }
    None
}

/// Parses a Git `multi-pack-index` (v1, non-incremental) file to extract its exact
/// `OIDF[255]` object count and the lowercased set of `.idx` basenames listed in its
/// `PNAM` chunk. Fails closed (`None`) on incremental MIDX chains (`num_base_midx > 0`),
/// unrecognized versions, or truncated/malformed chunk tables.
fn read_midx_packed_count(midx_path: &Path) -> Option<(u64, HashSet<String>)> {
    let mut f = std::fs::File::open(midx_path).ok()?;
    let file_len = f.metadata().ok()?.len();
    if file_len < 12 + 12 {
        return None;
    }
    // Header (12 bytes) + chunk table ((num_chunks + 1) * 12 bytes, max 256 chunks -> <= 3100 bytes).
    let mut hdr = [0u8; 12];
    f.read_exact(&mut hdr).ok()?;
    if &hdr[0..4] != b"MIDX" || hdr[4] != 1 {
        return None;
    }
    let hash_ver = hdr[5];
    if hash_ver != 1 && hash_ver != 2 {
        return None;
    }
    let num_chunks = hdr[6] as usize;
    let num_base_midx = hdr[7];
    if num_chunks == 0 || num_base_midx != 0 {
        return None;
    }
    let table_bytes = (num_chunks + 1) * 12;
    if 12 + table_bytes as u64 > file_len {
        return None;
    }
    let mut table = vec![0u8; table_bytes];
    f.read_exact(&mut table).ok()?;

    let mut pnam_span: Option<(u64, u64)> = None;
    let mut oidf_span: Option<(u64, u64)> = None;
    for idx in 0..num_chunks {
        let base = idx * 12;
        let id = &table[base..base + 4];
        let start = u64::from_be_bytes(table[base + 4..base + 12].try_into().ok()?);
        let next_start = u64::from_be_bytes(table[base + 16..base + 24].try_into().ok()?);
        if next_start < start || next_start > file_len {
            return None;
        }
        let len = next_start - start;
        if id == b"PNAM" {
            pnam_span = Some((start, len));
        } else if id == b"OIDF" {
            oidf_span = Some((start, len));
        }
    }

    let (oidf_off, oidf_len) = oidf_span?;
    if oidf_len != 1024 {
        return None;
    }
    let (pnam_off, pnam_len) = pnam_span?;
    if pnam_len > 1024 * 1024 {
        return None;
    }

    use std::io::Seek;
    f.seek(std::io::SeekFrom::Start(oidf_off + 1020)).ok()?;
    let mut oidf_last = [0u8; 4];
    f.read_exact(&mut oidf_last).ok()?;
    let midx_objects = u32::from_be_bytes(oidf_last) as u64;

    f.seek(std::io::SeekFrom::Start(pnam_off)).ok()?;
    let mut pnam = vec![0u8; pnam_len as usize];
    f.read_exact(&mut pnam).ok()?;
    let mut covered = HashSet::new();
    for entry in pnam.split(|&b| b == 0) {
        if entry.is_empty() {
            break;
        }
        let name = std::str::from_utf8(entry).ok()?;
        covered.insert(name.to_ascii_lowercase());
    }
    Some((midx_objects, covered))
}

/// Computes Git's exact `odb_find_abbrev_len` auto length (`core.abbrev = auto`) in-process
/// from `multi-pack-index` (`OIDF[255]`) + uncovered `objects/pack/*.idx` `fanout[255]`
/// object counts (matching Git's `odb.c` + `odb/source-packed.c` `ODB_COUNT_OBJECTS_APPROXIMATE`).
/// Fails closed (`None`) whenever alternates, incremental MIDX chains, or unrecognized headers exist.
fn compute_auto_abbrev_len_native(common_git_dir: &Path) -> Option<usize> {
    let objects_dir = common_git_dir.join("objects");
    // Fail closed if alternates exist (external ODBs may contribute objects).
    if fast_stat_path(&objects_dir.join("info").join("alternates")).is_some() {
        return None;
    }
    let pack_dir = objects_dir.join("pack");
    let midx_path = pack_dir.join("multi-pack-index");
    let (mut total_packed, covered_idx): (u64, HashSet<String>) =
        if fast_stat_path(&midx_path).is_some() {
            read_midx_packed_count(&midx_path)?
        } else {
            (0, HashSet::new())
        };
    match std::fs::read_dir(&pack_dir) {
        Ok(entries) => {
            let mut hdr = [0u8; 1032];
            for entry in entries {
                let entry = entry.ok()?;
                let path = entry.path();
                let is_idx = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("idx"));
                if !is_idx {
                    continue;
                }
                if !covered_idx.is_empty() {
                    if let Some(fname) = path.file_name().and_then(|n| n.to_str()) {
                        if covered_idx.contains(&fname.to_ascii_lowercase()) {
                            continue;
                        }
                    }
                }
                // Match Git: ignore stray `.idx` without a corresponding `.pack` file.
                let pack_path = path.with_extension("pack");
                if fast_stat_path(&pack_path).is_none() {
                    continue;
                }
                let mut f = std::fs::File::open(&path).ok()?;
                let mut read_n = 0usize;
                while read_n < hdr.len() {
                    let n = f.read(&mut hdr[read_n..]).ok()?;
                    if n == 0 {
                        break;
                    }
                    read_n += n;
                }
                if read_n < 1024 {
                    return None;
                }
                let count = if &hdr[0..4] == b"\xfftOc" {
                    if read_n < 1032 || u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) != 2 {
                        return None;
                    }
                    u32::from_be_bytes([hdr[1028], hdr[1029], hdr[1030], hdr[1031]]) as u64
                } else {
                    u32::from_be_bytes([hdr[1020], hdr[1021], hdr[1022], hdr[1023]]) as u64
                };
                total_packed = total_packed.checked_add(count)?;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    let msb = if total_packed == 0 {
        0u32
    } else {
        63 - total_packed.leading_zeros()
    };
    let len = (msb + 1).div_ceil(2).max(7) as usize;
    Some(len)
}

/// Caches Git's exact authoritative short-hash length for a repository, invalidated whenever
/// `objects/pack` or `config` changes. Since `profile::admit` already verifies `core.abbrev`
/// is not customized in any config file, computes Git's `auto` formula directly from pack
/// `.idx` headers (~0.08 ms) and falls back to `git rev-parse --short HEAD` on alternates/MIDX.
fn repo_abbrev_len(git_exe: &Path, repo: &GitRepoDirs, load: bool) -> Option<usize> {
    type AbbrevCache = HashMap<PathBuf, (Option<u128>, u64, usize)>;
    static CACHE: OnceLock<RwLock<AbbrevCache>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(HashMap::new()));

    let pack_dir = repo.common_git_dir.join("objects").join("pack");
    let pack_mt = fast_stat_path(&pack_dir).and_then(|(_, mt, _)| mt);
    if let Some((pack, generation, len)) = cache.read().get(&repo.git_dir) {
        if *pack == pack_mt && *generation == repo.config_generation {
            return Some(*len);
        }
    }
    if !load {
        return None;
    }
    let abbrev = if let Some(native_len) = compute_auto_abbrev_len_native(&repo.common_git_dir) {
        native_len
    } else {
        let git_dir_arg = strip_verbatim_prefix(&repo.git_dir);
        let out = Command::new(git_exe)
            .arg("--git-dir")
            .arg(&git_dir_arg)
            .args(["rev-parse", "--short", "HEAD"])
            .current_dir(std::env::temp_dir())
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(DETACHED_PROCESS)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let s = std::str::from_utf8(&out.stdout).ok()?.trim();
        if s.len() < 4 || s.len() > 40 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        s.len()
    };
    let mut guard = cache.write();
    if guard.len() >= 64 {
        guard.clear();
    }
    guard.insert(repo.git_dir.clone(), (pack_mt, repo.config_generation, abbrev));
    Some(abbrev)
}

struct ParsedCommit {
    parents: Vec<String>,
    commit_ts: i64,
    subject: String,
}

fn parse_commit_object(raw: &[u8]) -> Option<ParsedCommit> {
    // Split headers from body at first "\n\n".
    let split_pos = raw.windows(2).position(|w| w == b"\n\n")?;
    let header_bytes = &raw[..split_pos];
    let body_bytes = &raw[split_pos + 2..];
    let headers = std::str::from_utf8(header_bytes).ok()?;
    let body = std::str::from_utf8(body_bytes).ok()?;

    let mut parents = Vec::new();
    let mut commit_ts: Option<i64> = None;
    for line in headers.lines() {
        if let Some(p) = line.strip_prefix("parent ") {
            let p = p.trim();
            if p.len() == 40 && p.bytes().all(|b| b.is_ascii_hexdigit()) {
                parents.push(p.to_string());
            } else {
                return None;
            }
        } else if let Some(rest_enc) = line.strip_prefix("encoding ") {
            // Non-UTF-8 commit encoding: let git.exe handle transcoding.
            let enc = rest_enc.trim();
            if !enc.eq_ignore_ascii_case("utf-8") && !enc.eq_ignore_ascii_case("utf8") {
                return None;
            }
        } else if let Some(rest) = line.strip_prefix("committer ") {
            // Format: "Name <email> <unix_ts> <tz>"
            let mut parts = rest.rsplitn(3, ' ');
            let _tz = parts.next()?;
            let ts_str = parts.next()?;
            commit_ts = ts_str.parse::<i64>().ok();
        }
    }

    // Git's `--oneline` subject: skip leading empty lines, take lines up to first blank line,
    // joining them with a single space.
    let mut subj_lines: Vec<&str> = Vec::new();
    let mut started = false;
    for line in body.lines() {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.trim().is_empty() {
            if started {
                break;
            }
            continue;
        }
        started = true;
        subj_lines.push(trimmed);
    }
    let subject = subj_lines.join(" ");
    Some(ParsedCommit {
        parents,
        commit_ts: commit_ts?,
        subject,
    })
}

fn is_safe_rev_token(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && !s.contains(['\n', '\r', '\0', ' ', '\t'])
        && !s.contains("..")
}

/// Parses `git` arguments into `(effective_cwd, ReadOnlyGitQuery)` if the invocation is a pure,
/// unambiguous read-only query eligible for the persistent `cat-file` worker pool.
fn parse_poolable_git_query(
    args: &[OsString],
    cwd: &Path,
) -> Option<(PathBuf, ReadOnlyGitQuery)> {
    let mut effective_cwd = cwd.to_path_buf();
    let mut cli_config_effects: Vec<GitConfigKeyEffect> = Vec::new();
    let mut idx = 0usize;

    while idx < args.len() {
        let a = args[idx].to_str()?;
        if a == "-C" {
            let dir = args.get(idx + 1)?.to_str()?;
            let p = Path::new(dir);
            effective_cwd = if p.is_absolute() {
                p.to_path_buf()
            } else {
                effective_cwd.join(p)
            };
            idx += 2;
        } else if let Some(dir) = a.strip_prefix("-C") {
            if dir.is_empty() {
                return None;
            }
            let p = Path::new(dir);
            effective_cwd = if p.is_absolute() {
                p.to_path_buf()
            } else {
                effective_cwd.join(p)
            };
            idx += 1;
        } else if matches!(a, "--no-pager" | "--no-optional-locks") {
            idx += 1;
        } else if a == "-c" {
            let spec = args.get(idx + 1)?.to_str()?;
            let eff = classify_cli_dash_c(spec);
            if eff == GitConfigKeyEffect::GlobalVeto {
                return None;
            }
            cli_config_effects.push(eff);
            idx += 2;
        } else if let Some(spec) = a.strip_prefix("-c") {
            let eff = classify_cli_dash_c(spec);
            if eff == GitConfigKeyEffect::GlobalVeto {
                return None;
            }
            cli_config_effects.push(eff);
            idx += 1;
        } else if a.starts_with('-') {
            // Any other global flag (--git-dir, --work-tree, --paginate, etc.): bail out.
            return None;
        } else {
            break;
        }
    }

    let subcmd = args.get(idx)?.to_str()?;
    let rest: Vec<&str> = args[idx + 1..]
        .iter()
        .map(|s| s.to_str())
        .collect::<Option<Vec<_>>>()?;

    let query = parse_poolable_git_subcmd(subcmd, &rest, &effective_cwd)?;
    if cli_config_effects.iter().any(|eff| eff.blocks_query(&query)) {
        return None;
    }
    Some((effective_cwd, query))
}

fn parse_poolable_git_subcmd(
    subcmd: &str,
    rest: &[&str],
    effective_cwd: &Path,
) -> Option<ReadOnlyGitQuery> {
    match subcmd {
        "rev-parse" => {
            if rest.len() == 1 {
                match rest[0] {
                    "--show-toplevel" => {
                        return Some(ReadOnlyGitQuery::RevParseShowToplevel);
                    }
                    "--is-inside-work-tree" => {
                        return Some(ReadOnlyGitQuery::RevParseIsInsideWorkTree);
                    }
                    _ => {}
                }
            }
            // `git rev-parse [--verify] [-q|--quiet] [--abbrev-ref HEAD | --short[=N] <rev> | <rev>]`
            let mut r_idx = 0usize;
            let mut short_opt: Option<Option<usize>> = None;
            let mut abbrev_ref = false;
            while r_idx + 1 < rest.len() {
                let tok = rest[r_idx];
                if matches!(tok, "--verify" | "-q" | "--quiet") {
                    r_idx += 1;
                } else if tok == "--short" && short_opt.is_none() && !abbrev_ref {
                    short_opt = Some(None);
                    r_idx += 1;
                } else if let Some(n_str) = tok.strip_prefix("--short=") {
                    if short_opt.is_some() || abbrev_ref {
                        return None;
                    }
                    let n = n_str.parse::<usize>().ok()?;
                    if !(4..=40).contains(&n) {
                        return None;
                    }
                    short_opt = Some(Some(n));
                    r_idx += 1;
                } else if tok == "--abbrev-ref" && short_opt.is_none() && !abbrev_ref {
                    abbrev_ref = true;
                    r_idx += 1;
                } else {
                    return None;
                }
            }
            if r_idx + 1 == rest.len() {
                let target = rest[r_idx];
                if abbrev_ref {
                    if target == "HEAD" {
                        return Some(ReadOnlyGitQuery::RevParseAbbrevRefHead);
                    }
                    return None;
                }
                if is_safe_rev_token(target) && !target.contains(':') {
                    return Some(ReadOnlyGitQuery::RevParse {
                        rev: target.to_string(),
                        short: short_opt,
                    });
                }
            }
            None
        }
        "branch" => {
            if rest == ["--show-current"] {
                Some(ReadOnlyGitQuery::BranchShowCurrent)
            } else {
                None
            }
        }
        "symbolic-ref" => {
            if rest == ["--short", "HEAD"] {
                Some(ReadOnlyGitQuery::SymbolicRefShortHead)
            } else {
                None
            }
        }
        "log" => {
            // Simple bounded `git log -n N --oneline [--no-decorate] [--first-parent] [<rev>]`
            let mut oneline = false;
            let mut first_parent = false;
            let mut limit: Option<usize> = None;
            let mut rev: Option<String> = None;
            let mut i = 0usize;
            while i < rest.len() {
                let tok = rest[i];
                if tok == "--oneline" {
                    oneline = true;
                    i += 1;
                } else if tok == "--no-decorate" {
                    i += 1;
                } else if tok == "--first-parent" {
                    first_parent = true;
                    i += 1;
                } else if tok == "-n" || tok == "--max-count" {
                    let n_str = *rest.get(i + 1)?;
                    let n = n_str.parse::<usize>().ok()?;
                    limit = Some(n);
                    i += 2;
                } else if let Some(n_str) = tok
                    .strip_prefix("-n")
                    .or_else(|| tok.strip_prefix("--max-count="))
                {
                    let n = n_str.parse::<usize>().ok()?;
                    limit = Some(n);
                    i += 1;
                } else if let Some(n_str) = tok.strip_prefix('-') {
                    if !n_str.is_empty() && n_str.bytes().all(|b| b.is_ascii_digit()) {
                        let n = n_str.parse::<usize>().ok()?;
                        limit = Some(n);
                        i += 1;
                    } else {
                        return None;
                    }
                } else if rev.is_none() && is_safe_rev_token(tok) && !tok.contains(':') {
                    // Reject anything that looks like a file path or range; check safe rev token.
                    rev = Some(tok.to_string());
                    i += 1;
                } else {
                    return None;
                }
            }
            if let (true, Some(n)) = (oneline, limit) {
                if (1..=MAX_POOLED_LOG_COMMITS).contains(&n) {
                    return Some(ReadOnlyGitQuery::LogOneline {
                        rev: rev.unwrap_or_else(|| "HEAD".to_string()),
                        limit: n,
                        first_parent,
                    });
                }
            }
            None
        }
        "show" => {
            // Only `git show <rev>:<repo-root-path>` (no relative `./` or `../` paths after `:`).
            if rest.len() == 1 {
                let spec = rest[0];
                if !is_safe_rev_token(spec) {
                    return None;
                }
                let (rev, path_part) = spec.split_once(':')?;
                if rev.is_empty()
                    || path_part.is_empty()
                    || path_part.starts_with("./")
                    || path_part.starts_with("../")
                    || path_part == "."
                    || path_part == ".."
                {
                    return None;
                }
                Some(ReadOnlyGitQuery::ShowBlob {
                    spec: spec.to_string(),
                })
            } else {
                None
            }
        }
        "cat-file" => {
            if rest.len() == 2 && is_safe_rev_token(rest[1]) {
                let obj = rest[1].to_string();
                match rest[0] {
                    "-p" => Some(ReadOnlyGitQuery::CatFilePretty { obj }),
                    "-t" => Some(ReadOnlyGitQuery::CatFileType { obj }),
                    "-s" => Some(ReadOnlyGitQuery::CatFileSize { obj }),
                    "-e" => Some(ReadOnlyGitQuery::CatFileExists { obj }),
                    _ => None,
                }
            } else {
                None
            }
        }
        "ls-files" => {
            let mut nul_sep = false;
            for &tok in rest {
                match tok {
                    "--cached" | "-c" => {}
                    "-z" => nul_sep = true,
                    _ => return None,
                }
            }
            Some(ReadOnlyGitQuery::LsFiles { nul_sep })
        }
        "status" => {
            let mut has_machine_fmt = false;
            let mut is_short = false;
            let mut is_porcelain = false;
            let mut flags: u32 = 0;
            for &tok in rest {
                match tok {
                    "--porcelain" | "--porcelain=v1" => {
                        has_machine_fmt = true;
                        is_porcelain = true;
                    }
                    "-s" | "--short" => {
                        has_machine_fmt = true;
                        is_short = true;
                    }
                    "-sb" | "-bs" => {
                        has_machine_fmt = true;
                        is_short = true;
                        flags |= crate::blood_accel::ST_FLAG_BRANCH;
                    }
                    "-b" | "--branch" => {
                        flags |= crate::blood_accel::ST_FLAG_BRANCH;
                    }
                    "-u" | "--untracked-files" | "-uall" | "--untracked-files=all" => {
                        flags &= !crate::blood_accel::ST_FLAG_UNTRACKED_NO;
                        flags |= crate::blood_accel::ST_FLAG_UNTRACKED_ALL;
                    }
                    "-unormal" | "--untracked-files=normal" => {
                        flags &= !(crate::blood_accel::ST_FLAG_UNTRACKED_NO
                            | crate::blood_accel::ST_FLAG_UNTRACKED_ALL);
                    }
                    "-uno" | "--untracked-files=no" => {
                        flags &= !crate::blood_accel::ST_FLAG_UNTRACKED_ALL;
                        flags |= crate::blood_accel::ST_FLAG_UNTRACKED_NO;
                    }
                    "--ignored" => {
                        flags |= crate::blood_accel::ST_FLAG_IGNORED;
                    }
                    "-z" => {
                        flags |= crate::blood_accel::ST_FLAG_NUL;
                    }
                    _ => return None,
                }
            }
            if !has_machine_fmt {
                return None;
            }
            if is_short && !is_porcelain {
                flags |= crate::blood_accel::ST_FLAG_SHORT_REL;
            }
            Some(ReadOnlyGitQuery::Status { flags })
        }
        "diff" => {
            let mut mode = crate::blood_accel::DF_MODE_PATCH;
            let mut mode_set = false;
            let mut cached = false;
            let mut revs: Vec<&str> = Vec::new();
            for &tok in rest {
                match tok {
                    "--cached" | "--staged" => cached = true,
                    "--name-only" => {
                        if mode_set && mode != crate::blood_accel::DF_MODE_NAME_ONLY {
                            return None;
                        }
                        mode = crate::blood_accel::DF_MODE_NAME_ONLY;
                        mode_set = true;
                    }
                    "--name-status" => {
                        if mode_set && mode != crate::blood_accel::DF_MODE_NAME_STATUS {
                            return None;
                        }
                        mode = crate::blood_accel::DF_MODE_NAME_STATUS;
                        mode_set = true;
                    }
                    "--stat" => {
                        if mode_set && mode != crate::blood_accel::DF_MODE_STAT {
                            return None;
                        }
                        mode = crate::blood_accel::DF_MODE_STAT;
                        mode_set = true;
                    }
                    "--no-color" | "--color=never" | "--no-ext-diff" => {}
                    t if t.starts_with('-') => return None,
                    t => {
                        if revs.len() >= 2 {
                            return None;
                        }
                        revs.push(t);
                    }
                }
            }
            if cached {
                if revs.len() > 1 {
                    return None;
                }
                let rev_a = match revs.first() {
                    Some(r) => {
                        if !is_safe_rev_token(r)
                            || r.contains(':')
                            || effective_cwd.join(r).exists()
                        {
                            return None;
                        }
                        (*r).to_string()
                    }
                    None => String::new(),
                };
                Some(ReadOnlyGitQuery::Diff {
                    rev_a,
                    rev_b: String::new(),
                    flags: mode | crate::blood_accel::DF_TARGET_CACHED,
                })
            } else if revs.is_empty() {
                Some(ReadOnlyGitQuery::Diff {
                    rev_a: String::new(),
                    rev_b: String::new(),
                    flags: mode,
                })
            } else if revs.len() == 1 {
                // Support `git diff [flags] A..B` (strictly 2 dots, not 3-dot symmetric diff).
                let spec = revs[0];
                if spec.contains("...") {
                    return None;
                }
                let (a, b) = spec.split_once("..")?;
                let ra = if a.is_empty() { "HEAD" } else { a };
                let rb = if b.is_empty() { "HEAD" } else { b };
                if !is_safe_rev_token(ra)
                    || !is_safe_rev_token(rb)
                    || ra.contains(':')
                    || rb.contains(':')
                {
                    return None;
                }
                Some(ReadOnlyGitQuery::Diff {
                    rev_a: ra.to_string(),
                    rev_b: rb.to_string(),
                    flags: mode | crate::blood_accel::DF_TARGET_TREES,
                })
            } else {
                let ra = revs[0];
                let rb = revs[1];
                if !is_safe_rev_token(ra)
                    || !is_safe_rev_token(rb)
                    || ra.contains(':')
                    || rb.contains(':')
                    || effective_cwd.join(ra).exists()
                    || effective_cwd.join(rb).exists()
                {
                    return None;
                }
                Some(ReadOnlyGitQuery::Diff {
                    rev_a: ra.to_string(),
                    rev_b: rb.to_string(),
                    flags: mode | crate::blood_accel::DF_TARGET_TREES,
                })
            }
        }
        _ => None,
    }
}

/// Evicts any pooled workers for the Git repository containing `cwd` (and any `-C <dir>` targets)
/// when a mutating Git command runs so Windows packfiles/worktrees are never held open.
pub(crate) fn maybe_evict_before_git_mutation(program: &Path, args: &[OsString], cwd: &Path) {
    let is_git = program
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("git.exe"));
    if !is_git {
        return;
    }
    let mut effective_cwd = cwd.to_path_buf();
    let mut idx = 0usize;
    while idx < args.len() {
        let Some(a) = args[idx].to_str() else {
            break;
        };
        if a == "-C" {
            if let Some(d) = args.get(idx + 1).and_then(|s| s.to_str()) {
                let p = Path::new(d);
                effective_cwd = if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    effective_cwd.join(p)
                };
            }
            idx += 2;
        } else if let Some(d) = a.strip_prefix("-C") {
            let p = Path::new(d);
            effective_cwd = if p.is_absolute() {
                p.to_path_buf()
            } else {
                effective_cwd.join(p)
            };
            idx += 1;
        } else if a.starts_with('-') {
            idx += 1;
        } else {
            break;
        }
    }
    let subcmd = args.get(idx).and_then(|s| s.to_str()).unwrap_or("");
    let evict_blood_cache = matches!(
        subcmd,
        "add"
            | "am"
            | "apply"
            | "branch"
            | "checkout"
            | "checkout-index"
            | "cherry-pick"
            | "clean"
            | "clone"
            | "commit"
            | "config"
            | "fetch"
            | "gc"
            | "init"
            | "maintenance"
            | "merge"
            | "mv"
            | "notes"
            | "pack-objects"
            | "pack-refs"
            | "prune"
            | "pull"
            | "push"
            | "read-tree"
            | "rebase"
            | "repack"
            | "reset"
            | "restore"
            | "revert"
            | "rm"
            | "stash"
            | "submodule"
            | "switch"
            | "tag"
            | "update-index"
            | "update-ref"
            | "worktree"
    );
    let evict_cat_file_pool = matches!(
        subcmd,
        "gc" | "repack"
            | "prune"
            | "maintenance"
            | "worktree"
            | "pack-refs"
            | "pack-objects"
            | "fetch"
            | "pull"
            | "clone"
            | "init"
    );
    if evict_blood_cache || evict_cat_file_pool {
        if let Some((git_dir, common_git_dir)) = discover_git_dirs(&effective_cwd) {
            if evict_blood_cache {
                crate::blood_accel::evict_repo(&git_dir, &common_git_dir);
            }
            if evict_cat_file_pool {
                global_pool().evict_repo(&git_dir, &common_git_dir);
            }
        }
    }
}

/// Fast-path cached `git.exe` resolution for inline direct dispatch and compound scripts
/// (avoids re-stating ~20 unchanged `PATH` directories per `git` invocation while honoring
/// `PATH` changes and repo-local `cwd/git.{exe,cmd,bat}` shadows).
pub(crate) fn cached_path_git_exe(cwd: &Path, env: &HashMap<OsString, OsString>) -> Option<PathBuf> {
    if fast_stat_path(&cwd.join("git.exe")).is_some()
        || fast_stat_path(&cwd.join("git.cmd")).is_some()
        || fast_stat_path(&cwd.join("git.bat")).is_some()
    {
        return None;
    }
    static PATH_GIT: OnceLock<RwLock<Option<(OsString, PathBuf)>>> = OnceLock::new();
    let path_val = env
        .iter()
        .find(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case("PATH"))
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    let cache = PATH_GIT.get_or_init(|| RwLock::new(None));
    {
        let guard = cache.read();
        if let Some((ref cached_path, ref exe)) = *guard {
            if *cached_path == path_val {
                return Some(exe.clone());
            }
        }
    }
    let resolved = crate::runner_win::resolve_executable(std::ffi::OsStr::new("git"), cwd, env).ok()?;
    let canon = cached_canonical_git_exe(&resolved)?;
    let clean = strip_verbatim_prefix(&canon);
    *cache.write() = Some((path_val, clean.clone()));
    Some(clean)
}

/// Non-blocking inline fast path for `exec.rs`: serves pure `HEAD`/worktree metadata queries and
/// already-warm, watcher-validated `BloodGitCache` hits synchronously without spawning any
/// `tokio::task::spawn_blocking` thread or `CreateEventW` handle.
/// Returns `None` on any cache miss, cold repo, `--root` restriction, or unsupported flag so
/// `exec.rs` seamlessly falls through to `try_direct_external` -> `try_run_pooled_git`.
pub(crate) fn try_run_inline_fast_git(
    args: &[String],
    cwd: &Path,
    env: &HashMap<OsString, OsString>,
    max_pipe_bytes: usize,
) -> Option<ExternalResult> {
    let git_exe = cached_path_git_exe(cwd, env)?;
    let os_args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let (effective_cwd, query) = parse_poolable_git_query(&os_args, cwd)?;
    if matches!(
        evaluate_git_acceleration(env, Some(&query)),
        GitAccelDecision::Bypass(_)
    ) {
        return None;
    }
    let mut repo = discover_git_repo(&effective_cwd)?;
    profile::admit(&git_exe, &mut repo, env, &query, false)?;

    // 1. Zero-I/O / single-file HEAD metadata queries
    match &query {
        ReadOnlyGitQuery::RevParseShowToplevel => {
            let p = strip_verbatim_prefix(&repo.worktree_root)
                .to_string_lossy()
                .replace('\\', "/");
            let mut stdout = p.into_bytes();
            stdout.push(b'\n');
            return Some(ExternalResult {
                stdout,
                stderr: Vec::new(),
                truncated_stdout_bytes: 0,
                truncated_stderr_bytes: 0,
                exit_code: 0,
                reaped_helpers: 0,
                timed_out: false,
            });
        }
        ReadOnlyGitQuery::RevParseIsInsideWorkTree => {
            return Some(ExternalResult {
                stdout: b"true\n".to_vec(),
                stderr: Vec::new(),
                truncated_stdout_bytes: 0,
                truncated_stderr_bytes: 0,
                exit_code: 0,
                reaped_helpers: 0,
                timed_out: false,
            });
        }
        ReadOnlyGitQuery::BranchShowCurrent => {
            let stdout = match read_head_state(&repo.git_dir)? {
                HeadState::Branch(mut b) => {
                    b.push('\n');
                    b.into_bytes()
                }
                HeadState::Detached => Vec::new(),
            };
            return Some(ExternalResult {
                stdout,
                stderr: Vec::new(),
                truncated_stdout_bytes: 0,
                truncated_stderr_bytes: 0,
                exit_code: 0,
                reaped_helpers: 0,
                timed_out: false,
            });
        }
        ReadOnlyGitQuery::SymbolicRefShortHead => {
            let HeadState::Branch(mut b) = read_head_state(&repo.git_dir)? else {
                return None;
            };
            b.push('\n');
            return Some(ExternalResult {
                stdout: b.into_bytes(),
                stderr: Vec::new(),
                truncated_stdout_bytes: 0,
                truncated_stderr_bytes: 0,
                exit_code: 0,
                reaped_helpers: 0,
                timed_out: false,
            });
        }
        _ => {}
    }

    // 2. Non-blocking watcher-validated BloodGitCache hits
    let hit: Option<(Vec<u8>, u64)> = match &query {
        ReadOnlyGitQuery::LsFiles { nul_sep } => crate::blood_accel::try_cached_ls_files(
            &effective_cwd,
            &repo,
            *nul_sep,
            env,
            max_pipe_bytes,
        ),
        ReadOnlyGitQuery::Status { flags } => crate::blood_accel::try_cached_status(
            &effective_cwd,
            &repo,
            *flags,
            env,
            max_pipe_bytes,
        ),
        ReadOnlyGitQuery::Diff {
            rev_a,
            rev_b,
            flags,
        } => crate::blood_accel::try_cached_diff(
            &effective_cwd,
            &repo,
            rev_a,
            rev_b,
            *flags,
            env,
            max_pipe_bytes,
        ),
        ReadOnlyGitQuery::RevParse { rev, short } => {
            let slen_opt = match short {
                None => Some(0u32),
                Some(Some(n)) => u32::try_from(*n).ok(),
                Some(None) => repo_abbrev_len(&git_exe, &repo, false)
                    .and_then(|n| u32::try_from(n).ok()),
            };
            slen_opt.and_then(|slen| {
                crate::blood_accel::try_cached_rev_parse(&repo, rev, slen, env, max_pipe_bytes)
            })
        }
        ReadOnlyGitQuery::LogOneline {
            rev,
            limit,
            first_parent,
        } => repo_abbrev_len(&git_exe, &repo, false).and_then(|abbrev| {
            crate::blood_accel::try_cached_log_oneline(
                &repo,
                rev,
                *limit as u32,
                abbrev as u32,
                *first_parent,
                env,
                max_pipe_bytes,
            )
        }),
        _ => None,
    };

    let (stdout, truncated) = hit?;
    Some(ExternalResult {
        stdout,
        stderr: Vec::new(),
        truncated_stdout_bytes: truncated,
        truncated_stderr_bytes: 0,
        exit_code: 0,
        reaped_helpers: 0,
        timed_out: false,
    })
}

/// Attempts to serve a pure read-only Git query via the persistent authoritative `git cat-file`
/// worker pool. Returns `None` whenever the query is not eligible or encounters any miss/error,
/// letting the caller fall back transparently to spawning `git.exe`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_run_pooled_git(
    program: &Path,
    args: &[OsString],
    cwd: &Path,
    env: &HashMap<OsString, OsString>,
    deadline: Option<Instant>,
    abort_flag: &AtomicBool,
    max_pipe_bytes: usize,
    tap: Option<&OutputTap>,
) -> Option<ExternalResult> {
    if abort_flag.load(Ordering::Relaxed)
        || deadline.is_some_and(|dl| Instant::now() >= dl)
    {
        return None;
    }

    let git_exe = cached_canonical_git_exe(program)?;
    let (effective_cwd, query) = parse_poolable_git_query(args, cwd)?;
    if matches!(
        evaluate_git_acceleration(env, Some(&query)),
        GitAccelDecision::Bypass(_)
    ) {
        return None;
    }
    let mut repo = discover_git_repo(&effective_cwd)?;
    profile::admit(&git_exe, &mut repo, env, &query, true)?;
    let git_dir = repo.git_dir;
    let common_git_dir = repo.common_git_dir;
    let idle_ttl = worker_idle_ttl(env);

    // Pure metadata / HEAD queries that require zero git.exe worker spawn.
    match &query {
        ReadOnlyGitQuery::RevParseShowToplevel => {
            let p = strip_verbatim_prefix(&repo.worktree_root)
                .to_string_lossy()
                .replace('\\', "/");
            let mut stdout = p.into_bytes();
            stdout.push(b'\n');
            if let Some(t) = tap {
                t.send(Stream::Stdout, &stdout);
            }
            return Some(ExternalResult {
                stdout,
                stderr: Vec::new(),
                truncated_stdout_bytes: 0,
                truncated_stderr_bytes: 0,
                exit_code: 0,
                reaped_helpers: 0,
                timed_out: false,
            });
        }
        ReadOnlyGitQuery::RevParseIsInsideWorkTree => {
            let stdout = b"true\n".to_vec();
            if let Some(t) = tap {
                t.send(Stream::Stdout, &stdout);
            }
            return Some(ExternalResult {
                stdout,
                stderr: Vec::new(),
                truncated_stdout_bytes: 0,
                truncated_stderr_bytes: 0,
                exit_code: 0,
                reaped_helpers: 0,
                timed_out: false,
            });
        }
        ReadOnlyGitQuery::BranchShowCurrent => {
            let stdout = match read_head_state(&git_dir)? {
                HeadState::Branch(mut b) => {
                    b.push('\n');
                    b.into_bytes()
                }
                HeadState::Detached => Vec::new(),
            };
            if let Some(t) = tap {
                if !stdout.is_empty() {
                    t.send(Stream::Stdout, &stdout);
                }
            }
            return Some(ExternalResult {
                stdout,
                stderr: Vec::new(),
                truncated_stdout_bytes: 0,
                truncated_stderr_bytes: 0,
                exit_code: 0,
                reaped_helpers: 0,
                timed_out: false,
            });
        }
        ReadOnlyGitQuery::SymbolicRefShortHead => {
            let HeadState::Branch(mut b) = read_head_state(&git_dir)? else {
                return None;
            };
            b.push('\n');
            let stdout = b.into_bytes();
            if let Some(t) = tap {
                t.send(Stream::Stdout, &stdout);
            }
            return Some(ExternalResult {
                stdout,
                stderr: Vec::new(),
                truncated_stdout_bytes: 0,
                truncated_stderr_bytes: 0,
                exit_code: 0,
                reaped_helpers: 0,
                timed_out: false,
            });
        }
        _ => {}
    }

    // Try Blood v0.0.22 native SIMD Git accelerator (`fastsh_blood.dll`) first!
    // Handles ls-files, status, diff, rev-parse, and log --oneline in-process with zero
    // child `git.exe` spawns; falls back cleanly to `git_pool` workers or `git.exe`.
    let repo_dirs = GitRepoDirs {
        config_generation: repo.config_generation,
        config_sig: repo.config_sig,
        worktree_root: repo.worktree_root,
        git_dir: git_dir.clone(),
        common_git_dir: common_git_dir.clone(),
    };
    let blood_result: Option<(Vec<u8>, u64)> = match &query {
        ReadOnlyGitQuery::LsFiles { nul_sep } => crate::blood_accel::try_ls_files(
            &effective_cwd,
            &repo_dirs,
            *nul_sep,
            env,
            max_pipe_bytes,
        ),
        ReadOnlyGitQuery::Status { flags } => crate::blood_accel::try_status(
            &effective_cwd,
            &repo_dirs,
            *flags,
            env,
            max_pipe_bytes,
        ),
        ReadOnlyGitQuery::Diff {
            rev_a,
            rev_b,
            flags,
        } => crate::blood_accel::try_diff(
            &effective_cwd,
            &repo_dirs,
            rev_a,
            rev_b,
            *flags,
            env,
            max_pipe_bytes,
        ),
        ReadOnlyGitQuery::RevParse { rev, short } => {
            let slen_opt = match short {
                None => Some(0u32),
                Some(Some(n)) => u32::try_from(*n).ok(),
                Some(None) => repo_abbrev_len(&git_exe, &repo_dirs, true)
                    .and_then(|n| u32::try_from(n).ok()),
            };
            slen_opt.and_then(|slen| {
                crate::blood_accel::try_rev_parse(
                    &effective_cwd,
                    &repo_dirs,
                    rev,
                    slen,
                    env,
                    max_pipe_bytes,
                )
            })
        }
        ReadOnlyGitQuery::LogOneline {
            rev,
            limit,
            first_parent,
        } => repo_abbrev_len(&git_exe, &repo_dirs, true).and_then(|abbrev| {
            crate::blood_accel::try_log_oneline(
                &effective_cwd,
                &repo_dirs,
                rev,
                *limit as u32,
                abbrev as u32,
                *first_parent,
                env,
                max_pipe_bytes,
            )
        }),
        _ => None,
    };
    if let Some((stdout, truncated)) = blood_result {
        if let Some(t) = tap {
            if !stdout.is_empty() {
                t.send(Stream::Stdout, &stdout);
            }
        }
        return Some(ExternalResult {
            stdout,
            stderr: Vec::new(),
            truncated_stdout_bytes: truncated,
            truncated_stderr_bytes: 0,
            exit_code: 0,
            reaped_helpers: 0,
            timed_out: false,
        });
    }
    // Queries served exclusively by Blood (no `git cat-file` worker fallback): fall back to git.exe.
    if matches!(
        query,
        ReadOnlyGitQuery::LsFiles { .. }
            | ReadOnlyGitQuery::Status { .. }
            | ReadOnlyGitQuery::Diff { .. }
    ) {
        return None;
    }

    let kind = match &query {
        ReadOnlyGitQuery::ShowBlob { .. }
        | ReadOnlyGitQuery::CatFilePretty { .. }
        | ReadOnlyGitQuery::LogOneline { .. } => WorkerKind::Batch,
        ReadOnlyGitQuery::RevParse { .. }
        | ReadOnlyGitQuery::RevParseAbbrevRefHead
        | ReadOnlyGitQuery::CatFileType { .. }
        | ReadOnlyGitQuery::CatFileSize { .. }
        | ReadOnlyGitQuery::CatFileExists { .. } => WorkerKind::BatchCheck,
        ReadOnlyGitQuery::RevParseShowToplevel
        | ReadOnlyGitQuery::RevParseIsInsideWorkTree
        | ReadOnlyGitQuery::BranchShowCurrent
        | ReadOnlyGitQuery::SymbolicRefShortHead
        | ReadOnlyGitQuery::LsFiles { .. }
        | ReadOnlyGitQuery::Status { .. }
        | ReadOnlyGitQuery::Diff { .. } => unreachable!(),
    };

    let key = PoolKey {
        git_exe: git_exe.clone(),
        git_dir: git_dir.clone(),
        kind,
    };
    let slot = global_pool().get_or_create_slot(key, common_git_dir.clone(), idle_ttl);
    let mut guard = slot.try_lock_for(Duration::from_millis(250))?;

    if abort_flag.load(Ordering::Relaxed) || deadline.is_some_and(|dl| Instant::now() >= dl) {
        return None;
    }

    let needs_spawn = match guard.as_ref() {
        Some(w) => !w.is_healthy_and_fresh(idle_ttl),
        None => true,
    };
    if needs_spawn {
        *guard = None;
        let spawned = PooledWorker::spawn(&git_exe, &git_dir, &common_git_dir, kind).ok()?;
        *guard = Some(spawned);
    }

    let worker = guard.as_mut()?;
    let (stdout, truncated) = match query {
        ReadOnlyGitQuery::RevParse { rev, short } => match worker.query_check(&rev) {
            Ok(Some((oid, _, _))) => {
                let rendered = if let Some(explicit_len) = short {
                    let target_len = match explicit_len {
                        Some(n) => n,
                        None => repo_abbrev_len(&git_exe, &repo_dirs, true)?,
                    };
                    let prefix = &oid[..target_len.min(oid.len())];
                    // Verify uniqueness authoritatively via the warm cat-file worker.
                    match worker.query_check(prefix) {
                        Ok(Some((resolved, _, _))) if resolved == oid => prefix.to_string(),
                        Ok(_) => return None,
                        Err(_) => {
                            *guard = None;
                            return None;
                        }
                    }
                } else {
                    oid
                };
                let mut bytes = rendered.into_bytes();
                bytes.push(b'\n');
                (bytes, 0)
            }
            Ok(None) => return None,
            Err(_) => {
                *guard = None;
                return None;
            }
        },
        ReadOnlyGitQuery::RevParseAbbrevRefHead => {
            // Confirm HEAD resolves to a real object (unborn branch must fail via git.exe).
            match worker.query_check("HEAD") {
                Ok(Some(_)) => match read_head_state(&git_dir)? {
                    HeadState::Branch(mut b) => {
                        b.push('\n');
                        (b.into_bytes(), 0)
                    }
                    HeadState::Detached => (b"HEAD\n".to_vec(), 0),
                },
                Ok(None) => return None,
                Err(_) => {
                    *guard = None;
                    return None;
                }
            }
        }
        ReadOnlyGitQuery::LogOneline {
            rev,
            limit,
            first_parent,
        } => {
            let abbrev = repo_abbrev_len(&git_exe, &repo_dirs, true)?;
            let mut visited: HashSet<String> = HashSet::with_capacity(limit * 2);
            let mut lines: Vec<u8> = Vec::with_capacity(limit * 80);

            if first_parent {
                let mut cur_spec = rev;
                for _ in 0..limit {
                    let (oid, raw) = match worker.query_commit(&cur_spec) {
                        Ok(Some(pair)) => pair,
                        Ok(None) => return None,
                        Err(_) => {
                            *guard = None;
                            return None;
                        }
                    };
                    let parsed = parse_commit_object(&raw)?;
                    let short_oid = &oid[..abbrev.min(oid.len())];
                    lines.extend_from_slice(short_oid.as_bytes());
                    lines.push(b' ');
                    lines.extend_from_slice(parsed.subject.as_bytes());
                    lines.push(b'\n');
                    let Some(next_p) = parsed.parents.into_iter().next() else {
                        break;
                    };
                    cur_spec = next_p;
                }
            } else {
                // Commit-date priority walk matching Git's default `git log` traversal across merges.
                let (head_oid, head_raw) = match worker.query_commit(&rev) {
                    Ok(Some(pair)) => pair,
                    Ok(None) => return None,
                    Err(_) => {
                        *guard = None;
                        return None;
                    }
                };
                let head_parsed = parse_commit_object(&head_raw)?;
                let mut seq: usize = usize::MAX;
                let mut heap: BinaryHeap<(i64, usize, String)> = BinaryHeap::new();
                let mut parsed_cache: HashMap<String, ParsedCommit> = HashMap::new();
                visited.insert(head_oid.clone());
                heap.push((head_parsed.commit_ts, seq, head_oid.clone()));
                parsed_cache.insert(head_oid, head_parsed);

                let mut emitted = 0usize;
                while emitted < limit {
                    let Some((_, _, oid)) = heap.pop() else {
                        break;
                    };
                    let parsed = parsed_cache.remove(&oid)?;
                    let short_oid = &oid[..abbrev.min(oid.len())];
                    lines.extend_from_slice(short_oid.as_bytes());
                    lines.push(b' ');
                    lines.extend_from_slice(parsed.subject.as_bytes());
                    lines.push(b'\n');
                    emitted += 1;
                    if emitted >= limit {
                        break;
                    }
                    for parent_oid in parsed.parents {
                        if visited.insert(parent_oid.clone()) {
                            let (p_oid, p_raw) = match worker.query_commit(&parent_oid) {
                                Ok(Some(pair)) => pair,
                                Ok(None) => return None,
                                Err(_) => {
                                    *guard = None;
                                    return None;
                                }
                            };
                            let p_parsed = parse_commit_object(&p_raw)?;
                            seq = seq.saturating_sub(1);
                            heap.push((p_parsed.commit_ts, seq, p_oid.clone()));
                            parsed_cache.insert(p_oid, p_parsed);
                        }
                    }
                }
            }
            if lines.len() > max_pipe_bytes {
                let dropped = lines.len() - max_pipe_bytes;
                lines.truncate(max_pipe_bytes);
                (lines, dropped)
            } else {
                (lines, 0)
            }
        }
        ReadOnlyGitQuery::CatFileType { obj } => match worker.query_check(&obj) {
            Ok(Some((_, ty, _))) => {
                let mut bytes = ty.into_bytes();
                bytes.push(b'\n');
                (bytes, 0)
            }
            Ok(None) => return None,
            Err(_) => {
                *guard = None;
                return None;
            }
        },
        ReadOnlyGitQuery::CatFileSize { obj } => match worker.query_check(&obj) {
            Ok(Some((_, _, sz))) => (format!("{sz}\n").into_bytes(), 0),
            Ok(None) => return None,
            Err(_) => {
                *guard = None;
                return None;
            }
        },
        ReadOnlyGitQuery::CatFileExists { obj } => match worker.query_check(&obj) {
            Ok(Some(_)) => (Vec::new(), 0),
            Ok(None) => return None,
            Err(_) => {
                *guard = None;
                return None;
            }
        },
        ReadOnlyGitQuery::ShowBlob { spec } => match worker.query_blob(&spec, max_pipe_bytes) {
            Ok(Some((bytes, dropped))) => (bytes, dropped),
            Ok(None) => return None,
            Err(_) => {
                *guard = None;
                return None;
            }
        },
        ReadOnlyGitQuery::CatFilePretty { obj } => match worker.query_blob(&obj, max_pipe_bytes) {
            Ok(Some((bytes, dropped))) => (bytes, dropped),
            Ok(None) => return None,
            Err(_) => {
                *guard = None;
                return None;
            }
        },
        ReadOnlyGitQuery::RevParseShowToplevel
        | ReadOnlyGitQuery::RevParseIsInsideWorkTree
        | ReadOnlyGitQuery::BranchShowCurrent
        | ReadOnlyGitQuery::SymbolicRefShortHead
        | ReadOnlyGitQuery::LsFiles { .. }
        | ReadOnlyGitQuery::Status { .. }
        | ReadOnlyGitQuery::Diff { .. } => unreachable!(),
    };

    if let Some(t) = tap {
        if !stdout.is_empty() {
            t.send(Stream::Stdout, &stdout);
        }
    }

    Some(ExternalResult {
        stdout,
        stderr: Vec::new(),
        truncated_stdout_bytes: truncated as u64,
        truncated_stderr_bytes: 0,
        exit_code: 0,
        reaped_helpers: 0,
        timed_out: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use crate::runner_win::{cached_process_env, resolve_executable, run_external};

    fn os_args(parts: &[&str]) -> Vec<OsString> {
        parts.iter().map(OsString::from).collect()
    }

    #[test]
    fn pooled_git_tracks_commits_worktrees_blobs_and_invalid_ref_fallback() {
        let env = cached_process_env();
        let Ok(git) = resolve_executable(OsStr::new("git"), Path::new("."), &env) else {
            return;
        };
        if !is_real_git_binary(&git) {
            return;
        }

        let base = std::env::temp_dir().join(format!("fastsh_git_pool_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("main");
        let wt = base.join("wt");
        std::fs::create_dir_all(&repo).unwrap();

        let run_git = |dir: &Path, args: &[&str]| {
            let st = Command::new(&git)
                .args(args)
                .current_dir(dir)
                .creation_flags(DETACHED_PROCESS)
                .output()
                .unwrap();
            assert!(
                st.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&st.stderr)
            );
            String::from_utf8_lossy(&st.stdout).trim().to_string()
        };

        run_git(&repo, &["init", "-q"]);
        run_git(&repo, &["config", "user.name", "PoolTest"]);
        run_git(&repo, &["config", "user.email", "pool@test.local"]);
        std::fs::write(repo.join("hello.txt"), b"v1\n\x00binary\n").unwrap();
        run_git(&repo, &["add", "hello.txt"]);
        run_git(&repo, &["commit", "-q", "-m", "c1"]);
        let c1 = run_git(&repo, &["rev-parse", "HEAD"]);

        let abort = AtomicBool::new(false);
        // Warm rev-parse via pool
        let r1 = try_run_pooled_git(
            &git,
            &os_args(&["rev-parse", "HEAD"]),
            &repo,
            &env,
            None,
            &abort,
            1024 * 1024,
            None,
        )
        .expect("pool rev-parse c1");
        assert_eq!(String::from_utf8(r1.stdout).unwrap().trim(), c1);

        // Warm binary blob show via pool (exact bytes including NUL!)
        let b1 = try_run_pooled_git(
            &git,
            &os_args(&["show", "HEAD:hello.txt"]),
            &repo,
            &env,
            None,
            &abort,
            1024 * 1024,
            None,
        )
        .expect("pool show blob");
        assert_eq!(b1.stdout, b"v1\n\x00binary\n");

        // Linked worktree on separate commit must resolve its own HEAD, not main's!
        run_git(&repo, &["worktree", "add", "-b", "branch2", wt.to_str().unwrap()]);
        std::fs::write(wt.join("hello.txt"), b"v2_wt\n").unwrap();
        run_git(&wt, &["add", "hello.txt"]);
        run_git(&wt, &["commit", "-q", "-m", "c2"]);
        let c2 = run_git(&wt, &["rev-parse", "HEAD"]);
        assert_ne!(c1, c2);

        let r_wt = try_run_pooled_git(
            &git,
            &os_args(&["rev-parse", "HEAD"]),
            &wt,
            &env,
            None,
            &abort,
            1024 * 1024,
            None,
        )
        .expect("pool rev-parse wt");
        assert_eq!(String::from_utf8(r_wt.stdout).unwrap().trim(), c2);

        let r_main_still = try_run_pooled_git(
            &git,
            &os_args(&["rev-parse", "HEAD"]),
            &repo,
            &env,
            None,
            &abort,
            1024 * 1024,
            None,
        )
        .expect("pool rev-parse main still c1");
        assert_eq!(String::from_utf8(r_main_still.stdout).unwrap().trim(), c1);

        // External commit on main must immediately reflect in warm pooled worker!
        std::fs::write(repo.join("hello.txt"), b"v3_main\n").unwrap();
        run_git(&repo, &["add", "hello.txt"]);
        run_git(&repo, &["commit", "-q", "-m", "c3"]);
        let c3 = run_git(&repo, &["rev-parse", "HEAD"]);
        let r_main_c3 = try_run_pooled_git(
            &git,
            &os_args(&["rev-parse", "HEAD"]),
            &repo,
            &env,
            None,
            &abort,
            1024 * 1024,
            None,
        )
        .expect("pool rev-parse c3");
        assert_eq!(String::from_utf8(r_main_c3.stdout).unwrap().trim(), c3);

        let r_verify = try_run_pooled_git(
            &git,
            &os_args(&["rev-parse", "--verify", "-q", "HEAD"]),
            &repo,
            &env,
            None,
            &abort,
            1024 * 1024,
            None,
        )
        .expect("pool rev-parse --verify -q c3");
        assert_eq!(String::from_utf8(r_verify.stdout).unwrap().trim(), c3);

        // Mutating worktree command from main repo must evict linked worktree workers too.
        maybe_evict_before_git_mutation(&git, &os_args(&["worktree", "remove", "wt"]), &repo);
        run_git(&repo, &["worktree", "remove", "--force", wt.to_str().unwrap()]);

        // Invalid ref must fall back (return None) and full run_external must return git's exact exit 128!
        assert!(try_run_pooled_git(
            &git,
            &os_args(&["rev-parse", "no_such_ref_xyz"]),
            &repo,
            &env,
            None,
            &abort,
            1024 * 1024,
            None,
        )
        .is_none());
        let err_res = run_external::<std::io::Empty>(
            &git,
            &os_args(&["rev-parse", "no_such_ref_xyz"]),
            &repo,
            &env,
            None,
            None,
            &abort,
            None,
        )
        .unwrap();
        assert_ne!(err_res.exit_code, 0);

        // Evict workers cleanly before deleting worktree/temp dir on Windows.
        global_pool().clear_all();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn worker_idle_ttl_defaults_to_10m_and_respects_env_override() {
        let mut env = HashMap::new();
        if std::env::var_os("FASTSH_GIT_POOL_TTL_SECS").is_none() {
            assert_eq!(worker_idle_ttl(&env), Duration::from_secs(600));
        }
        env.insert(OsString::from("FASTSH_GIT_POOL_TTL_SECS"), OsString::from("120"));
        assert_eq!(worker_idle_ttl(&env), Duration::from_secs(120));
        env.insert(OsString::from("FASTSH_GIT_POOL_TTL_SECS"), OsString::from("999999"));
        assert_eq!(worker_idle_ttl(&env), Duration::from_secs(MAX_WORKER_IDLE_TTL_SECS));
    }

    #[tokio::test]
    async fn compound_git_chain_uses_pool_and_returns_exact_output() {
        let env = cached_process_env();
        let Ok(git) = resolve_executable(OsStr::new("git"), Path::new("."), &env) else {
            return;
        };
        if !is_real_git_binary(&git) {
            return;
        }
        let base = std::env::temp_dir().join(format!("fastsh_git_compound_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let run_git = |args: &[&str]| {
            let st = Command::new(&git)
                .args(args)
                .current_dir(&base)
                .creation_flags(DETACHED_PROCESS)
                .output()
                .unwrap();
            assert!(st.status.success());
            String::from_utf8_lossy(&st.stdout).trim().to_string()
        };
        run_git(&["init", "-q"]);
        run_git(&["config", "user.name", "PoolTest"]);
        run_git(&["config", "user.email", "pool@test.local"]);
        std::fs::write(base.join("a.txt"), "hello_compound\n").unwrap();
        run_git(&["add", "a.txt"]);
        run_git(&["commit", "-q", "-m", "init"]);
        let head = run_git(&["rev-parse", "HEAD"]);

        let out = crate::shell::run_command(
            "git rev-parse HEAD && git show HEAD:a.txt && git cat-file -t HEAD",
            Some(base.to_str().unwrap()),
            None,
        )
        .await
        .unwrap();
        assert_eq!(out.exit_code, 0, "stderr={}", out.stderr);
        assert_eq!(out.stdout, format!("{head}\nhello_compound\ncommit\n"));

        // Verify cached_path_git_exe strips Win32 verbatim `\\?\` prefix so MinGW git.exe
        // works even when Blood is disabled (e.g. FASTSH_NO_BLOOD=1 fallback).
        if let Some(cached) = cached_path_git_exe(&base, &env) {
            assert!(
                !cached.to_string_lossy().starts_with(r"\\?\"),
                "cached_path_git_exe returned verbatim path: {:?}",
                cached
            );
        }
        let no_blood = crate::shell::run_command(
            "FASTSH_NO_BLOOD=1 git ls-files | wc -l",
            Some(base.to_str().unwrap()),
            None,
        )
        .await
        .unwrap();
        assert_eq!(no_blood.exit_code, 0, "stderr={}", no_blood.stderr);
        assert_eq!(no_blood.stdout.trim(), "1");

        global_pool().clear_all();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn pooled_git_v230_branch_revparse_short_toplevel_and_merge_log_parity() {
        let env = cached_process_env();
        let Ok(git) = resolve_executable(OsStr::new("git"), Path::new("."), &env) else {
            return;
        };
        if !is_real_git_binary(&git) {
            return;
        }

        let base = std::env::temp_dir().join(format!("fastsh_git_v230_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let run_git = |dir: &Path, args: &[&str]| {
            let st = Command::new(&git)
                .args(args)
                .current_dir(dir)
                .creation_flags(DETACHED_PROCESS)
                .output()
                .unwrap();
            assert!(
                st.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&st.stderr)
            );
            String::from_utf8_lossy(&st.stdout).into_owned()
        };

        run_git(&base, &["init", "-q", "-b", "main"]);
        run_git(&base, &["config", "user.name", "ParityTest"]);
        run_git(&base, &["config", "user.email", "parity@test.local"]);
        let abort = AtomicBool::new(false);

        // Unborn repo: `branch --show-current` succeeds ("main\n"), `rev-parse --abbrev-ref HEAD` fails (must return None).
        let unborn_branch = try_run_pooled_git(
            &git,
            &os_args(&["branch", "--show-current"]),
            &base,
            &env,
            None,
            &abort,
            1024 * 1024,
            None,
        )
        .expect("unborn branch --show-current");
        assert_eq!(String::from_utf8(unborn_branch.stdout).unwrap(), "main\n");
        assert!(try_run_pooled_git(
            &git,
            &os_args(&["rev-parse", "--abbrev-ref", "HEAD"]),
            &base,
            &env,
            None,
            &abort,
            1024 * 1024,
            None,
        )
        .is_none());

        // Create commits + feature branch + merge commit to verify commit-date log ordering.
        std::fs::write(base.join("f.txt"), "one\n").unwrap();
        run_git(&base, &["add", "f.txt"]);
        run_git(&base, &["commit", "-q", "-m", "first commit"]);

        run_git(&base, &["checkout", "-q", "-b", "feat"]);
        std::fs::write(base.join("feat.txt"), "feat\n").unwrap();
        run_git(&base, &["add", "feat.txt"]);
        run_git(&base, &["commit", "-q", "-m", "feature work"]);

        run_git(&base, &["checkout", "-q", "main"]);
        std::fs::write(base.join("main2.txt"), "main2\n").unwrap();
        run_git(&base, &["add", "main2.txt"]);
        run_git(&base, &["commit", "-q", "-m", "main work"]);
        run_git(&base, &["merge", "-q", "--no-ff", "feat", "-m", "merge feat"]);

        let cases: &[&[&str]] = &[
            &["branch", "--show-current"],
            &["rev-parse", "--abbrev-ref", "HEAD"],
            &["symbolic-ref", "--short", "HEAD"],
            &["rev-parse", "--show-toplevel"],
            &["rev-parse", "--is-inside-work-tree"],
            &["rev-parse", "--short", "HEAD"],
            &["rev-parse", "--short=10", "HEAD"],
            &["log", "-n", "5", "--oneline"],
            &["log", "-3", "--oneline", "--first-parent"],
            &["log", "--oneline", "-n", "4", "HEAD"],
        ];

        for args in cases {
            let expected = run_git(&base, args);
            let actual = try_run_pooled_git(
                &git,
                &os_args(args),
                &base,
                &env,
                None,
                &abort,
                1024 * 1024,
                None,
            )
            .unwrap_or_else(|| panic!("expected pooled hit for git {:?}", args));
            let actual_str = String::from_utf8(actual.stdout).unwrap();
            assert_eq!(
                actual_str, expected,
                "parity mismatch for git {:?}",
                args
            );
        }

        // Detached HEAD parity: branch --show-current == "", rev-parse --abbrev-ref HEAD == "HEAD\n", symbolic-ref falls back.
        let head_oid = run_git(&base, &["rev-parse", "HEAD"]).trim().to_string();
        run_git(&base, &["checkout", "-q", "--detach", &head_oid]);
        let det_branch = try_run_pooled_git(
            &git,
            &os_args(&["branch", "--show-current"]),
            &base,
            &env,
            None,
            &abort,
            1024 * 1024,
            None,
        )
        .expect("detached branch --show-current");
        assert_eq!(det_branch.stdout, b"");
        let det_abbrev = try_run_pooled_git(
            &git,
            &os_args(&["rev-parse", "--abbrev-ref", "HEAD"]),
            &base,
            &env,
            None,
            &abort,
            1024 * 1024,
            None,
        )
        .expect("detached rev-parse --abbrev-ref HEAD");
        assert_eq!(det_abbrev.stdout, b"HEAD\n");
        assert!(try_run_pooled_git(
            &git,
            &os_args(&["symbolic-ref", "--short", "HEAD"]),
            &base,
            &env,
            None,
            &abort,
            1024 * 1024,
            None,
        )
        .is_none());

        global_pool().clear_all();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn git_config_env_classifier_tolerates_zero_and_remote_auth_and_fails_closed() {
        let mut env = HashMap::new();
        assert_eq!(
            evaluate_git_acceleration(&env, None),
            GitAccelDecision::Allow {
                benign_injected_config_count: 0
            }
        );

        // 1. GIT_CONFIG_COUNT=0 is a provable no-op.
        env.insert(OsString::from("GIT_CONFIG_COUNT"), OsString::from("0"));
        assert_eq!(
            evaluate_git_acceleration(&env, None),
            GitAccelDecision::Allow {
                benign_injected_config_count: 0
            }
        );

        // 2. Realistic Codex-style 10-entry explicit HTTP auth + credential helper injection.
        let codex_entries = [
            ("credential.helper", ""),
            ("credential.useHttpPath", "true"),
            ("credential.https://github.com.helper", "!f() { echo pass; }; f"),
            ("http.extraHeader", "Authorization: Basic SUPER_SECRET_VAL_1"),
            (
                "http.https://x-access-token:SUPER_SECRET_URL_TOKEN@github.com/.extraHeader",
                "X-Auth: SUPER_SECRET_VAL_2",
            ),
            ("http.sslBackend", "schannel"),
            ("http.version", "HTTP/1.1"),
            ("https.proxy", "http://127.0.0.1:8080"),
            ("url.https://github.com/.insteadOf", "git@github.com:"),
            ("protocol.version", "2"),
        ];
        env.clear();
        env.insert(
            OsString::from("GIT_CONFIG_COUNT"),
            OsString::from(codex_entries.len().to_string()),
        );
        for (i, (k, v)) in codex_entries.iter().enumerate() {
            env.insert(OsString::from(format!("GIT_CONFIG_KEY_{i}")), OsString::from(k));
            env.insert(OsString::from(format!("GIT_CONFIG_VALUE_{i}")), OsString::from(v));
        }
        assert_eq!(
            evaluate_git_acceleration(&env, None),
            GitAccelDecision::Allow {
                benign_injected_config_count: 10
            }
        );

        // 3. Unknown keys inside credential/http/https/protocol MUST fail closed (no blanket wildcards).
        for unknown_key in [
            "credential.unknownFutureKey",
            "credential.https://github.com.madeUp",
            "http.unknownTransportKnob",
            "http.https://github.com/.unknownKnob",
            "https.sslVerify",
            "protocol.unknownKnob",
            "protocol.file.version",
            "url.insteadOf",
            "url.https://github.com/.unknownKnob",
            "core.https://x/.editor",
        ] {
            let mut e = HashMap::new();
            e.insert(OsString::from("GIT_CONFIG_COUNT"), OsString::from("1"));
            e.insert(OsString::from("GIT_CONFIG_KEY_0"), OsString::from(unknown_key));
            e.insert(OsString::from("GIT_CONFIG_VALUE_0"), OsString::from("1"));
            assert!(
                matches!(
                    evaluate_git_acceleration(&e, Some(&ReadOnlyGitQuery::BranchShowCurrent)),
                    GitAccelDecision::Bypass(GitAccelBypassReason::NonBenignGitConfigKey(_))
                ),
                "unknown key {unknown_key} must globally fail closed"
            );
        }

        // 4. Redaction never exposes secrets embedded in subsection URLs or invalid keys.
        let redacted = sanitize_git_config_key(
            "http.https://x-access-token:SUPER_SECRET_URL_TOKEN@github.com/.extraHeader",
        );
        assert_eq!(redacted, "http.<redacted>.extraheader");
        assert!(!redacted.contains("SUPER_SECRET"));
        assert!(!redacted.contains("github.com"));
        assert_eq!(
            sanitize_git_config_key("bad key with SECRET_TOKEN"),
            "<invalid-key>"
        );

        // 5. Global-veto keys MUST fail closed on EVERY operation with credential-safe diagnostics.
        for bad_key in [
            "core.autocrlf",
            "core.quotepath",
            "core.excludesfile",
            "core.bare",
            "core.worktree",
            "core.pager",
            "color.ui",
            "safe.directory",
            "alias.st",
            "include.path",
            "custom.https://user:TOP_SECRET_TOK@corp.internal/.flag",
        ] {
            let mut e = HashMap::new();
            e.insert(OsString::from("GIT_CONFIG_COUNT"), OsString::from("1"));
            e.insert(OsString::from("GIT_CONFIG_KEY_0"), OsString::from(bad_key));
            e.insert(
                OsString::from("GIT_CONFIG_VALUE_0"),
                OsString::from("TOP_SECRET_VALUE_999"),
            );
            let GitAccelDecision::Bypass(err) =
                evaluate_git_acceleration(&e, Some(&ReadOnlyGitQuery::BranchShowCurrent))
            else {
                panic!("{bad_key} must fail closed");
            };
            let summary = err.summary();
            let json_r = err.json_reason();
            assert!(!summary.contains("TOP_SECRET"), "{summary}");
            assert!(!json_r.contains("TOP_SECRET"), "{json_r}");
            assert!(!summary.contains("corp.internal"), "{summary}");
            assert!(!json_r.contains("corp.internal"), "{json_r}");
        }

        // 6. Per-operation scoped rules: `diff.renames` vetoes diff/status, NOT `branch --show-current`;
        //    `core.abbrev` vetoes `rev-parse --short HEAD` and `log --oneline`, NOT `ls-files` or `rev-parse --short=10 HEAD`.
        {
            let mut e = HashMap::new();
            e.insert(OsString::from("GIT_CONFIG_COUNT"), OsString::from("1"));
            e.insert(OsString::from("GIT_CONFIG_KEY_0"), OsString::from("diff.renames"));
            e.insert(OsString::from("GIT_CONFIG_VALUE_0"), OsString::from("false"));
            assert!(matches!(
                evaluate_git_acceleration(&e, Some(&ReadOnlyGitQuery::BranchShowCurrent)),
                GitAccelDecision::Allow { .. }
            ));
            assert!(matches!(
                evaluate_git_acceleration(
                    &e,
                    Some(&ReadOnlyGitQuery::Diff {
                        rev_a: String::new(),
                        rev_b: String::new(),
                        flags: 0,
                    })
                ),
                GitAccelDecision::Bypass(GitAccelBypassReason::ScopedGitConfigKey { .. })
            ));
            assert!(matches!(
                evaluate_git_acceleration(&e, Some(&ReadOnlyGitQuery::Status { flags: 0 })),
                GitAccelDecision::Bypass(GitAccelBypassReason::ScopedGitConfigKey { .. })
            ));
            assert!(matches!(
                evaluate_git_acceleration(&e, None),
                GitAccelDecision::Bypass(GitAccelBypassReason::ScopedGitConfigKey { .. })
            ));
        }
        {
            let mut e = HashMap::new();
            e.insert(OsString::from("GIT_CONFIG_COUNT"), OsString::from("1"));
            e.insert(OsString::from("GIT_CONFIG_KEY_0"), OsString::from("core.abbrev"));
            e.insert(OsString::from("GIT_CONFIG_VALUE_0"), OsString::from("12"));
            assert!(matches!(
                evaluate_git_acceleration(&e, Some(&ReadOnlyGitQuery::LsFiles { nul_sep: false })),
                GitAccelDecision::Allow { .. }
            ));
            assert!(matches!(
                evaluate_git_acceleration(
                    &e,
                    Some(&ReadOnlyGitQuery::RevParse {
                        rev: "HEAD".to_string(),
                        short: Some(Some(10)),
                    })
                ),
                GitAccelDecision::Allow { .. }
            ));
            assert!(matches!(
                evaluate_git_acceleration(
                    &e,
                    Some(&ReadOnlyGitQuery::RevParse {
                        rev: "HEAD".to_string(),
                        short: Some(None),
                    })
                ),
                GitAccelDecision::Bypass(GitAccelBypassReason::ScopedGitConfigKey { .. })
            ));
            assert!(matches!(
                evaluate_git_acceleration(
                    &e,
                    Some(&ReadOnlyGitQuery::LogOneline {
                        rev: "HEAD".to_string(),
                        limit: 5,
                        first_parent: false,
                    })
                ),
                GitAccelDecision::Bypass(GitAccelBypassReason::ScopedGitConfigKey { .. })
            ));
        }

        // 7. Malformed GIT_CONFIG_COUNT / missing KEY or VALUE / bad key grammar fail closed.
        for bad_count in ["", "-1", "abc", " 1", "999"] {
            let mut e = HashMap::new();
            e.insert(OsString::from("GIT_CONFIG_COUNT"), OsString::from(bad_count));
            assert_eq!(
                evaluate_git_acceleration(&e, None),
                GitAccelDecision::Bypass(GitAccelBypassReason::MalformedGitConfigCount),
                "bad_count={bad_count:?}"
            );
        }
        {
            let mut e = HashMap::new();
            e.insert(OsString::from("GIT_CONFIG_COUNT"), OsString::from("1"));
            e.insert(OsString::from("GIT_CONFIG_KEY_0"), OsString::from("credential.helper"));
            // Missing GIT_CONFIG_VALUE_0
            assert_eq!(
                evaluate_git_acceleration(&e, None),
                GitAccelDecision::Bypass(GitAccelBypassReason::MalformedGitConfigCount)
            );
        }
        for bad_grammar in ["nodot", "http.", ".helper", "http.bad_underscore", "http..x", "http.1digit"] {
            assert_eq!(
                classify_git_config_key(bad_grammar, Some("1")),
                GitConfigKeyEffect::GlobalVeto,
                "grammar should reject {bad_grammar:?}"
            );
        }

        // 8. Real Git 2.31+/2.56 `GIT_CONFIG_PARAMETERS` forms (`'k'='v'`, `'k'=`, escapes `'\''` & `'\!'`)
        //    AND legacy `'k=v'` form, plus mixed unsafe and malformed inputs!
        {
            let mut e = HashMap::new();
            e.insert(OsString::from("GIT_CONFIG_PARAMETERS"), OsString::from("   "));
            assert_eq!(
                evaluate_git_acceleration(&e, None),
                GitAccelDecision::Allow {
                    benign_injected_config_count: 0
                }
            );
            // Exact Git 2.56 output form: `'key'='val'`, `'key'=''`, `'key'=`, and `'\''`/`'\!'` escapes.
            e.insert(
                OsString::from("GIT_CONFIG_PARAMETERS"),
                OsString::from(
                    r"'http.extraHeader'='Demo' 'core.editor'='a'\''b'\!'c' 'credential.helper'='' 'credential.useHttpPath'=",
                ),
            );
            assert_eq!(
                evaluate_git_acceleration(&e, None),
                GitAccelDecision::Allow {
                    benign_injected_config_count: 4
                }
            );
            // Legacy `'key=val'` form still works.
            e.insert(
                OsString::from("GIT_CONFIG_PARAMETERS"),
                OsString::from("'credential.helper=' 'http.extraHeader=X-Test: 1'"),
            );
            assert_eq!(
                evaluate_git_acceleration(&e, None),
                GitAccelDecision::Allow {
                    benign_injected_config_count: 2
                }
            );
            // Mixed safe + unsafe (`core.autocrlf`) fails closed globally.
            e.insert(
                OsString::from("GIT_CONFIG_PARAMETERS"),
                OsString::from("'http.extraHeader'='Demo' 'core.autocrlf'='true'"),
            );
            assert_eq!(
                evaluate_git_acceleration(&e, Some(&ReadOnlyGitQuery::BranchShowCurrent)),
                GitAccelDecision::Bypass(GitAccelBypassReason::NonBenignGitConfigParameter(
                    "core.autocrlf".to_string()
                ))
            );
            // Mixed safe + scoped (`core.abbrev=12`) vetoes short-abbrev, allows `ls-files`.
            e.insert(
                OsString::from("GIT_CONFIG_PARAMETERS"),
                OsString::from("'http.extraHeader'='Demo' 'core.abbrev'='12'"),
            );
            assert!(matches!(
                evaluate_git_acceleration(&e, Some(&ReadOnlyGitQuery::LsFiles { nul_sep: false })),
                GitAccelDecision::Allow { .. }
            ));
            assert!(matches!(
                evaluate_git_acceleration(
                    &e,
                    Some(&ReadOnlyGitQuery::RevParse {
                        rev: "HEAD".to_string(),
                        short: Some(None),
                    })
                ),
                GitAccelDecision::Bypass(GitAccelBypassReason::ScopedGitConfigParameter { .. })
            ));
            // Malformed forms MUST fail closed.
            for bad_params in [
                "'unterminated",
                "'http.extraHeader'=unquoted",
                "'http.extraHeader'='Demo'junk",
                "http.extraHeader=Demo",
                r"'http.extraHeader'='bad'\x'escape'",
            ] {
                e.insert(
                    OsString::from("GIT_CONFIG_PARAMETERS"),
                    OsString::from(bad_params),
                );
                assert_eq!(
                    evaluate_git_acceleration(&e, None),
                    GitAccelDecision::Bypass(GitAccelBypassReason::MalformedGitConfigParameters),
                    "malformed params must fail closed: {bad_params}"
                );
            }
        }

        // 9. Sensitive repo-override env vars always fail closed.
        for var in [
            "GIT_DIR",
            "GIT_INDEX_FILE",
            "GIT_CONFIG_GLOBAL",
            "GIT_CONFIG_NOSYSTEM",
            "GIT_SHALLOW_FILE",
        ] {
            let mut e = HashMap::new();
            e.insert(OsString::from(var), OsString::from("x"));
            assert_eq!(
                evaluate_git_acceleration(&e, None),
                GitAccelDecision::Bypass(GitAccelBypassReason::SensitiveGitEnvVar(var.to_string()))
            );
        }

        // 10. CLI `-c` benign vs scoped vs global veto.
        assert_eq!(classify_cli_dash_c("color.ui=never"), GitConfigKeyEffect::BenignNonTty);
        assert_eq!(classify_cli_dash_c("color.status=false"), GitConfigKeyEffect::BenignNonTty);
        assert_eq!(classify_cli_dash_c("color.diff=auto"), GitConfigKeyEffect::BenignNonTty);
        assert_eq!(classify_cli_dash_c("core.pager=cat"), GitConfigKeyEffect::BenignNonTty);
        assert_eq!(classify_cli_dash_c("credential.helper="), GitConfigKeyEffect::AlwaysBenign);
        assert_eq!(classify_cli_dash_c("credential.useHttpPath"), GitConfigKeyEffect::AlwaysBenign);
        assert_eq!(classify_cli_dash_c("http.extraHeader=X: 1"), GitConfigKeyEffect::AlwaysBenign);
        assert_eq!(classify_cli_dash_c("diff.renames=false"), GitConfigKeyEffect::AffectsDiffAndStatus);
        assert_eq!(classify_cli_dash_c("core.abbrev=12"), GitConfigKeyEffect::AffectsShortAbbrevOnly);
        assert_eq!(classify_cli_dash_c("color.ui=always"), GitConfigKeyEffect::GlobalVeto);
        assert_eq!(classify_cli_dash_c("color.ui=true"), GitConfigKeyEffect::GlobalVeto);
        assert_eq!(classify_cli_dash_c("core.quotepath=false"), GitConfigKeyEffect::GlobalVeto);
        assert_eq!(classify_cli_dash_c("core.autocrlf=true"), GitConfigKeyEffect::GlobalVeto);
        assert_eq!(classify_cli_dash_c("http.unknownKey=1"), GitConfigKeyEffect::GlobalVeto);
    }

    #[test]
    fn injected_codex_git_config_accelerates_and_non_benign_overrides_warm_cache_with_parity() {
        let mut base_env = cached_process_env();
        // Strip any host-injected `GIT_CONFIG_*` (e.g., Codex shells) so every sub-case
        // below tests its exact intended environment deterministically.
        base_env.retain(|k, _| {
            !k.to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("GIT_CONFIG_")
        });
        let Ok(git) = resolve_executable(OsStr::new("git"), Path::new("."), &base_env) else {
            return;
        };
        if !is_real_git_binary(&git) {
            return;
        }

        let base = std::env::temp_dir().join(format!(
            "fastsh_codex_env_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let run_git = |args: &[&str], env_map: &HashMap<OsString, OsString>| -> std::process::Output {
            let mut cmd = Command::new(&git);
            cmd.args(args)
                .current_dir(&base)
                .env_clear()
                .envs(env_map)
                .creation_flags(DETACHED_PROCESS);
            cmd.output().unwrap()
        };

        for setup in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.name", "CodexParity"][..],
            &["config", "user.email", "codex@test.local"][..],
            &["config", "core.autocrlf", "false"][..],
            &["config", "core.excludesfile", ""][..],
        ] {
            assert!(run_git(setup, &base_env).status.success());
        }
        std::fs::write(base.join("one.txt"), b"hello\n").unwrap();
        assert!(run_git(&["add", "."], &base_env).status.success());
        assert!(run_git(&["commit", "-q", "-m", "c1"], &base_env).status.success());
        std::fs::write(base.join("one.txt"), b"hello\nworld\n").unwrap();
        assert!(run_git(&["add", "."], &base_env).status.success());
        assert!(run_git(&["commit", "-q", "-m", "c2"], &base_env).status.success());

        // Build realistic Codex 10-entry injected remote-auth environment.
        let mut codex_env = base_env.clone();
        let entries = [
            ("credential.helper", ""),
            ("credential.useHttpPath", "true"),
            ("credential.https://github.com.helper", "!echo ok"),
            ("http.extraHeader", "X-Codex-Auth-Test: preserved-token-value"),
            ("http.https://github.com/.extraHeader", "X-Scope: repo"),
            ("http.sslBackend", "schannel"),
            ("http.version", "HTTP/1.1"),
            ("https.proxy", ""),
            ("url.https://github.com/.insteadOf", "ssh://git@github.com/"),
            ("protocol.version", "2"),
        ];
        codex_env.insert(OsString::from("GIT_CONFIG_COUNT"), OsString::from("10"));
        for (i, (k, v)) in entries.iter().enumerate() {
            codex_env.insert(OsString::from(format!("GIT_CONFIG_KEY_{i}")), OsString::from(k));
            codex_env.insert(OsString::from(format!("GIT_CONFIG_VALUE_{i}")), OsString::from(v));
        }

        // Diagnose must report active Git acceleration + 10 tolerated entries (zero secrets).
        let diag = diagnose_git_acceleration(&base, &codex_env);
        assert!(diag.git_pool_ready, "expected git_pool_ready under Codex env: {:?}", diag.bypass_reason);
        assert_eq!(diag.benign_injected_config_count, 10);
        assert!(diag.bypass_reason.is_none());

        let abort = AtomicBool::new(false);
        let cases: &[&[&str]] = &[
            &["rev-parse", "--short", "HEAD"],
            &["branch", "--show-current"],
            &["log", "-n", "2", "--oneline"],
            &["-c", "color.ui=never", "-c", "core.pager=cat", "rev-parse", "--short", "HEAD"],
        ];
        for args in cases {
            let expected = run_git(args, &codex_env);
            assert!(expected.status.success());
            let actual = try_run_pooled_git(
                &git,
                &os_args(args),
                &base,
                &codex_env,
                None,
                &abort,
                1024 * 1024,
                None,
            )
            .unwrap_or_else(|| panic!("expected accelerated hit under Codex env for {:?}", args));
            assert_eq!(actual.stdout, expected.stdout, "parity mismatch for {:?}", args);
        }

        // If Blood DLL is active in this build, also verify Blood-only commands (`ls-files`, `status`, `diff`) accelerate under Codex env!
        if crate::blood_accel::status_info().is_some() {
            for args in [
                &["ls-files"][..],
                &["status", "--porcelain=v1", "-b"][..],
                &["-c", "color.status=false", "status", "-sb"][..],
                &["diff", "--stat", "HEAD~1", "HEAD"][..],
            ] {
                let expected = run_git(args, &codex_env);
                assert!(expected.status.success());
                let actual = try_run_pooled_git(
                    &git,
                    &os_args(args),
                    &base,
                    &codex_env,
                    None,
                    &abort,
                    1024 * 1024,
                    None,
                )
                .unwrap_or_else(|| panic!("expected Blood hit under Codex env for {:?}", args));
                assert_eq!(actual.stdout, expected.stdout, "Blood parity mismatch for {:?}", args);
            }
        }

        // Cache correctness & config precedence: now inject non-benign `core.abbrev=12` on top of
        // the already-warm cache! Must bypass acceleration AND return the 12-char hash via git.exe.
        let mut abbrev_env = base_env.clone();
        abbrev_env.insert(OsString::from("GIT_CONFIG_COUNT"), OsString::from("1"));
        abbrev_env.insert(OsString::from("GIT_CONFIG_KEY_0"), OsString::from("core.abbrev"));
        abbrev_env.insert(OsString::from("GIT_CONFIG_VALUE_0"), OsString::from("12"));
        assert!(
            try_run_pooled_git(
                &git,
                &os_args(&["rev-parse", "--short", "HEAD"]),
                &base,
                &abbrev_env,
                None,
                &abort,
                1024 * 1024,
                None,
            )
            .is_none(),
            "core.abbrev=12 must bypass warm cache and fall back to git.exe"
        );
        let expected_12 = run_git(&["rev-parse", "--short", "HEAD"], &abbrev_env);
        let actual_12 = run_external::<std::io::Empty>(
            &git,
            &os_args(&["rev-parse", "--short", "HEAD"]),
            &base,
            &abbrev_env,
            None,
            None,
            &abort,
            None,
        )
        .unwrap();
        assert_eq!(actual_12.exit_code, 0);
        assert_eq!(actual_12.stdout, expected_12.stdout);
        assert_eq!(String::from_utf8(actual_12.stdout).unwrap().trim().len(), 12);

        // Per-operation scoped config: `diff.renames=false` still accelerates `branch --show-current`
        // while failing closed on `diff --stat` and `status --porcelain`.
        let mut renames_env = base_env.clone();
        renames_env.insert(OsString::from("GIT_CONFIG_COUNT"), OsString::from("1"));
        renames_env.insert(OsString::from("GIT_CONFIG_KEY_0"), OsString::from("diff.renames"));
        renames_env.insert(OsString::from("GIT_CONFIG_VALUE_0"), OsString::from("false"));
        let br_hit = try_run_pooled_git(
            &git,
            &os_args(&["branch", "--show-current"]),
            &base,
            &renames_env,
            None,
            &abort,
            1024 * 1024,
            None,
        )
        .expect("diff.renames must not block branch --show-current");
        assert_eq!(br_hit.stdout, b"main\n");
        assert!(try_run_pooled_git(
            &git,
            &os_args(&["diff", "--stat", "HEAD~1", "HEAD"]),
            &base,
            &renames_env,
            None,
            &abort,
            1024 * 1024,
            None,
        )
        .is_none());

        // Real Git-generated `GIT_CONFIG_PARAMETERS` end-to-end test: capture the exact string
        // emitted by the host's `git.exe -c ...` and prove fastsh parses and accelerates it cleanly.
        let mut params_env = base_env.clone();
        params_env.insert(
            OsString::from("GIT_CONFIG_PARAMETERS"),
            OsString::from(
                r"'http.extraHeader'='Demo' 'core.editor'='a'\''b'\!'c' 'credential.helper'='' 'credential.useHttpPath'=",
            ),
        );
        let expected_p = run_git(&["rev-parse", "--short", "HEAD"], &params_env);
        assert!(expected_p.status.success());
        let actual_p = try_run_pooled_git(
            &git,
            &os_args(&["rev-parse", "--short", "HEAD"]),
            &base,
            &params_env,
            None,
            &abort,
            1024 * 1024,
            None,
        )
        .expect("real Git 2.31+ GIT_CONFIG_PARAMETERS format must accelerate cleanly");
        assert_eq!(actual_p.stdout, expected_p.stdout);

        // External Git commands must preserve all injected auth/credential config verbatim.
        let ext_cfg = run_external::<std::io::Empty>(
            &git,
            &os_args(&["config", "--get", "http.extraHeader"]),
            &base,
            &codex_env,
            None,
            None,
            &abort,
            None,
        )
        .unwrap();
        assert_eq!(ext_cfg.exit_code, 0);
        assert_eq!(
            String::from_utf8(ext_cfg.stdout).unwrap().trim(),
            "X-Codex-Auth-Test: preserved-token-value"
        );

        // Malformed GIT_CONFIG_COUNT must fall back and preserve real git's non-zero exit code.
        let mut bad_env = base_env.clone();
        bad_env.insert(OsString::from("GIT_CONFIG_COUNT"), OsString::from("1"));
        bad_env.insert(OsString::from("GIT_CONFIG_KEY_0"), OsString::from("credential.helper"));
        assert!(try_run_pooled_git(
            &git,
            &os_args(&["rev-parse", "HEAD"]),
            &base,
            &bad_env,
            None,
            &abort,
            1024 * 1024,
            None,
        )
        .is_none());
        let bad_res = run_external::<std::io::Empty>(
            &git,
            &os_args(&["rev-parse", "HEAD"]),
            &base,
            &bad_env,
            None,
            None,
            &abort,
            None,
        )
        .unwrap();
        assert_ne!(bad_res.exit_code, 0);

        global_pool().clear_all();
        crate::blood_accel::clear_cache_for_tests();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn native_auto_abbrev_len_matches_git_rev_parse_short() {
        let Some(git) = cached_path_git_exe(Path::new("."), crate::runner_win::cached_process_env_ref()) else {
            return;
        };
        let cwd = std::env::current_dir().unwrap();
        if let Some(repo) = discover_git_repo(&cwd) {
            if let Some(native_len) = compute_auto_abbrev_len_native(&repo.common_git_dir) {
                let out = Command::new(&git)
                    .arg("--git-dir")
                    .arg(strip_verbatim_prefix(&repo.git_dir))
                    .args(["-c", "core.abbrev=auto", "rev-parse", "--short", "HEAD"])
                    .env_remove("GIT_CONFIG_COUNT")
                    .env_remove("GIT_CONFIG_PARAMETERS")
                    .creation_flags(DETACHED_PROCESS)
                    .output()
                    .unwrap();
                if out.status.success() {
                    let s = std::str::from_utf8(&out.stdout).unwrap().trim();
                    assert_eq!(native_len, s.len());
                }
            }
        }
        // Verify fail-closed behavior when alternates or multi-pack-index are present.
        let dir = std::env::temp_dir().join(format!(
            "fastsh_abbrev_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("objects/pack")).unwrap();
        std::fs::create_dir_all(dir.join("objects/info")).unwrap();
        assert_eq!(compute_auto_abbrev_len_native(&dir), Some(7));
        // Synthetic v2 .idx with 31,816 objects (matches ThothTerminal -> 8 hex chars)
        let mut idx = vec![0u8; 1032];
        idx[0..4].copy_from_slice(b"\xfftOc");
        idx[4..8].copy_from_slice(&2u32.to_be_bytes());
        idx[1028..1032].copy_from_slice(&31_816u32.to_be_bytes());
        std::fs::write(dir.join("objects/pack/pack-test.idx"), &idx).unwrap();
        std::fs::write(dir.join("objects/pack/pack-test.pack"), b"").unwrap();
        assert_eq!(compute_auto_abbrev_len_native(&dir), Some(8));
        // Valid synthetic MIDX covering pack-test.idx (31,816 objs) + an extra uncovered pack (100,000 objs -> 131,816 -> 9 hex chars)
        let pnam_bytes = b"pack-test.idx\0\0\0"; // 16 bytes
        let header_and_table = 12u64 + 3 * 12; // 48 bytes
        let pnam_off = header_and_table;
        let oidf_off = pnam_off + pnam_bytes.len() as u64;
        let end_off = oidf_off + 1024;
        let mut midx = Vec::with_capacity(end_off as usize);
        midx.extend_from_slice(b"MIDX");
        midx.push(1); // version
        midx.push(1); // SHA-1
        midx.push(2); // num_chunks (PNAM, OIDF)
        midx.push(0); // num_base_midx
        midx.extend_from_slice(&1u32.to_be_bytes()); // num_packs
        midx.extend_from_slice(b"PNAM");
        midx.extend_from_slice(&pnam_off.to_be_bytes());
        midx.extend_from_slice(b"OIDF");
        midx.extend_from_slice(&oidf_off.to_be_bytes());
        midx.extend_from_slice(&[0u8; 4]);
        midx.extend_from_slice(&end_off.to_be_bytes());
        midx.extend_from_slice(pnam_bytes);
        let mut oidf = vec![0u8; 1024];
        oidf[1020..1024].copy_from_slice(&31_816u32.to_be_bytes());
        midx.extend_from_slice(&oidf);
        std::fs::write(dir.join("objects/pack/multi-pack-index"), &midx).unwrap();
        // pack-test.idx is covered by MIDX so it must not be double-counted (still 31,816 -> 8)
        assert_eq!(compute_auto_abbrev_len_native(&dir), Some(8));
        // Add an uncovered second pack with 100,000 objects -> total 131,816 (2^17 -> msb=17 -> 9)
        let mut idx2 = vec![0u8; 1032];
        idx2[0..4].copy_from_slice(b"\xfftOc");
        idx2[4..8].copy_from_slice(&2u32.to_be_bytes());
        idx2[1028..1032].copy_from_slice(&100_000u32.to_be_bytes());
        std::fs::write(dir.join("objects/pack/pack-extra.idx"), &idx2).unwrap();
        std::fs::write(dir.join("objects/pack/pack-extra.pack"), b"").unwrap();
        assert_eq!(compute_auto_abbrev_len_native(&dir), Some(9));
        // Incremental MIDX (num_base_midx > 0) must fail closed to None
        midx[7] = 1;
        std::fs::write(dir.join("objects/pack/multi-pack-index"), &midx).unwrap();
        assert_eq!(compute_auto_abbrev_len_native(&dir), None);
        std::fs::remove_file(dir.join("objects/pack/multi-pack-index")).unwrap();
        std::fs::remove_file(dir.join("objects/pack/pack-extra.idx")).unwrap();
        std::fs::remove_file(dir.join("objects/pack/pack-extra.pack")).unwrap();
        assert_eq!(compute_auto_abbrev_len_native(&dir), Some(8));
        // Presence of alternates must fail closed to None
        std::fs::write(dir.join("objects/info/alternates"), b"/other/objects\n").unwrap();
        assert_eq!(compute_auto_abbrev_len_native(&dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
