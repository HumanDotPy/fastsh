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

/// Checks whether `env` sets any Git repository-override variable that alters repo/object lookup.
fn has_custom_git_env(env: &HashMap<OsString, OsString>) -> bool {
    const SENSITIVE_KEYS: &[&str] = &[
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_NAMESPACE",
        "GIT_REPLACE_REF_BASE",
        "GIT_NO_REPLACE_OBJECTS",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
        "GIT_CONFIG_NOSYSTEM",
    ];
    env.keys().any(|k| {
        let s = k.to_string_lossy();
        SENSITIVE_KEYS
            .iter()
            .any(|sk| s.eq_ignore_ascii_case(sk))
    })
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

/// Checks whether repo config or user global gitconfig configures `log.decorate` explicitly,
/// in which case `git log --oneline` may emit decorations even when piped.
fn has_custom_log_decorate(common_git_dir: &Path) -> bool {
    let check_file = |p: PathBuf| -> bool {
        let Ok(text) = std::fs::read_to_string(p) else {
            return false;
        };
        text.lines().any(|l| {
            let t = l.trim();
            !t.starts_with('#')
                && !t.starts_with(';')
                && t.to_ascii_lowercase().starts_with("decorate")
                && t.contains('=')
        })
    };
    if check_file(common_git_dir.join("config")) {
        return true;
    }
    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        if check_file(PathBuf::from(home).join(".gitconfig")) {
            return true;
        }
    }
    false
}

/// Caches Git's exact authoritative short-hash length for a repository, invalidated whenever
/// `objects/pack` or `config` changes. Populated once per repo via `git rev-parse --short HEAD`.
fn repo_abbrev_len(git_exe: &Path, git_dir: &Path, common_git_dir: &Path) -> Option<usize> {
    type AbbrevCache = HashMap<PathBuf, (Option<u128>, Option<u128>, usize)>;
    static CACHE: OnceLock<RwLock<AbbrevCache>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(HashMap::new()));

    let pack_dir = common_git_dir.join("objects").join("pack");
    let pack_mt = fast_stat_path(&pack_dir).and_then(|(_, mt, _)| mt);
    let cfg_mt = fast_stat_path(&common_git_dir.join("config")).and_then(|(_, mt, _)| mt);

    {
        let guard = cache.read();
        if let Some((c_pack, c_cfg, len)) = guard.get(common_git_dir) {
            if *c_pack == pack_mt && *c_cfg == cfg_mt {
                return Some(*len);
            }
        }
    }

    let git_dir_arg = strip_verbatim_prefix(git_dir);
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
    let abbrev = s.len();
    let mut guard = cache.write();
    if guard.len() >= 64 {
        guard.clear();
    }
    guard.insert(common_git_dir.to_path_buf(), (pack_mt, cfg_mt, abbrev));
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
        } else if a.starts_with('-') {
            // Any other global flag (-c, --git-dir, --work-tree, --paginate, etc.): bail out.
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

    match subcmd {
        "rev-parse" => {
            if rest.len() == 1 {
                match rest[0] {
                    "--show-toplevel" => {
                        return Some((effective_cwd, ReadOnlyGitQuery::RevParseShowToplevel));
                    }
                    "--is-inside-work-tree" => {
                        return Some((effective_cwd, ReadOnlyGitQuery::RevParseIsInsideWorkTree));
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
                        return Some((effective_cwd, ReadOnlyGitQuery::RevParseAbbrevRefHead));
                    }
                    return None;
                }
                if is_safe_rev_token(target) && !target.contains(':') {
                    return Some((
                        effective_cwd,
                        ReadOnlyGitQuery::RevParse {
                            rev: target.to_string(),
                            short: short_opt,
                        },
                    ));
                }
            }
            None
        }
        "branch" => {
            if rest.as_slice() == ["--show-current"] {
                Some((effective_cwd, ReadOnlyGitQuery::BranchShowCurrent))
            } else {
                None
            }
        }
        "symbolic-ref" => {
            if rest.as_slice() == ["--short", "HEAD"] {
                Some((effective_cwd, ReadOnlyGitQuery::SymbolicRefShortHead))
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
                    return Some((
                        effective_cwd,
                        ReadOnlyGitQuery::LogOneline {
                            rev: rev.unwrap_or_else(|| "HEAD".to_string()),
                            limit: n,
                            first_parent,
                        },
                    ));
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
                Some((
                    effective_cwd,
                    ReadOnlyGitQuery::ShowBlob {
                        spec: spec.to_string(),
                    },
                ))
            } else {
                None
            }
        }
        "cat-file" => {
            if rest.len() == 2 && is_safe_rev_token(rest[1]) {
                let obj = rest[1].to_string();
                match rest[0] {
                    "-p" => Some((effective_cwd, ReadOnlyGitQuery::CatFilePretty { obj })),
                    "-t" => Some((effective_cwd, ReadOnlyGitQuery::CatFileType { obj })),
                    "-s" => Some((effective_cwd, ReadOnlyGitQuery::CatFileSize { obj })),
                    "-e" => Some((effective_cwd, ReadOnlyGitQuery::CatFileExists { obj })),
                    _ => None,
                }
            } else {
                None
            }
        }
        "ls-files" => {
            let mut nul_sep = false;
            for tok in rest {
                match tok {
                    "--cached" | "-c" => {}
                    "-z" => nul_sep = true,
                    _ => return None,
                }
            }
            Some((effective_cwd, ReadOnlyGitQuery::LsFiles { nul_sep }))
        }
        "status" => {
            let mut has_machine_fmt = false;
            let mut is_short = false;
            let mut is_porcelain = false;
            let mut flags: u32 = 0;
            for tok in rest {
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
            Some((effective_cwd, ReadOnlyGitQuery::Status { flags }))
        }
        "diff" => {
            let mut mode = crate::blood_accel::DF_MODE_PATCH;
            let mut mode_set = false;
            let mut cached = false;
            let mut revs: Vec<&str> = Vec::new();
            for tok in rest {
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
                Some((
                    effective_cwd,
                    ReadOnlyGitQuery::Diff {
                        rev_a,
                        rev_b: String::new(),
                        flags: mode | crate::blood_accel::DF_TARGET_CACHED,
                    },
                ))
            } else if revs.is_empty() {
                Some((
                    effective_cwd,
                    ReadOnlyGitQuery::Diff {
                        rev_a: String::new(),
                        rev_b: String::new(),
                        flags: mode,
                    },
                ))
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
                Some((
                    effective_cwd,
                    ReadOnlyGitQuery::Diff {
                        rev_a: ra.to_string(),
                        rev_b: rb.to_string(),
                        flags: mode | crate::blood_accel::DF_TARGET_TREES,
                    },
                ))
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
                Some((
                    effective_cwd,
                    ReadOnlyGitQuery::Diff {
                        rev_a: ra.to_string(),
                        rev_b: rb.to_string(),
                        flags: mode | crate::blood_accel::DF_TARGET_TREES,
                    },
                ))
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
    if is_pool_disabled(env) || has_custom_git_env(env) {
        return None;
    }
    let git_exe = cached_path_git_exe(cwd, env)?;
    let os_args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let (effective_cwd, query) = parse_poolable_git_query(&os_args, cwd)?;
    let repo = discover_git_repo(&effective_cwd)?;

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

    if matches!(query, ReadOnlyGitQuery::LogOneline { .. })
        && has_custom_log_decorate(&repo.common_git_dir)
    {
        return None;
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
                Some(None) => repo_abbrev_len(&git_exe, &repo.git_dir, &repo.common_git_dir)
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
        } => repo_abbrev_len(&git_exe, &repo.git_dir, &repo.common_git_dir).and_then(|abbrev| {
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
        || is_pool_disabled(env)
        || has_custom_git_env(env)
    {
        return None;
    }

    let git_exe = cached_canonical_git_exe(program)?;
    let (effective_cwd, query) = parse_poolable_git_query(args, cwd)?;
    let repo = discover_git_repo(&effective_cwd)?;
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

    if matches!(query, ReadOnlyGitQuery::LogOneline { .. })
        && has_custom_log_decorate(&common_git_dir)
    {
        return None;
    }

    // Try Blood v0.0.22 native SIMD Git accelerator (`fastsh_blood.dll`) first!
    // Handles ls-files, status, diff, rev-parse, and log --oneline in-process with zero
    // child `git.exe` spawns; falls back cleanly to `git_pool` workers or `git.exe`.
    let repo_dirs = GitRepoDirs {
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
                Some(None) => repo_abbrev_len(&git_exe, &git_dir, &common_git_dir)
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
        } => repo_abbrev_len(&git_exe, &git_dir, &common_git_dir).and_then(|abbrev| {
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
                        None => repo_abbrev_len(&git_exe, &git_dir, &common_git_dir)?,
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
            let abbrev = repo_abbrev_len(&git_exe, &git_dir, &common_git_dir)?;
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
}
