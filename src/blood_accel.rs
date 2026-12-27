//! Dynamic loader and watcher-validated cache for `fastsh_blood.dll`, the Blood v0.0.25
//! native SIMD Git accelerator (`blood_accel/`).
//!
//! Architecture & safety guarantees:
//! - Optional dynamic load (`LoadLibraryW`) next to `fastsh.exe` (or `FASTSH_BLOOD_DLL`, or
//!   dev build `blood_accel/fastsh_blood.dll`); if absent, mismatched ABI, or disabled via
//!   `FASTSH_NO_BLOOD=1`, `fastsh` falls back transparently to `git_pool` and `git.exe`.
//! - Every worker thread calling into the Blood `cdylib` registers once via `blood_thread_enter()`
//!   and releases cleanly on thread exit via `blood_thread_leave()` inside a `thread_local!` guard.
//! - Every FFI call checks `blood_last_trap_code() == 0`; any trap or `-1` return falls back to
//!   authoritative `git.exe`.
//! - Output buffers resize automatically on `-2` (buffer too small) up to `MAX_BLOOD_OUTPUT_BYTES`.
//! - Optional in-memory result cache (`FASTSH_NO_GIT_CACHE=1` disables) is validated on every hit
//!   by both `workspace_cache::DirWatcher` (`reset_epoch`, `mutation_seq`) for working-tree queries
//!   and direct Win32 metadata stats on `.git/{HEAD,index,config,packed-refs,refs/...}` for all
//!   queries, and is evicted synchronously before any mutating `git` command.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{c_void, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::RwLock;

use crate::git_pool::GitRepoDirs;
use crate::runner_win::{fast_stat_path, to_wide_null};
use crate::workspace_cache::{self, DirWatcher};

pub(crate) const EXPECTED_ABI_VERSION: u32 = 30002;

/// Embedded `fastsh_blood.dll` payload (compiled in by `build.rs` on x86_64 builds when
/// `blood_accel/fastsh_blood.dll` is present) so `fastsh install` materializes the accelerator
/// automatically from a single standalone `.exe`.
pub(crate) fn embedded_dll_bytes() -> Option<&'static [u8]> {
    #[cfg(fastsh_embedded_blood)]
    {
        Some(include_bytes!(concat!(
            env!("OUT_DIR"),
            "/embedded_fastsh_blood.dll"
        )))
    }
    #[cfg(not(fastsh_embedded_blood))]
    {
        None
    }
}

/// Returns true if this host CPU supports the ISA required by `fastsh_blood.dll` (x86_64 AVX2).
pub(crate) fn cpu_supports_blood() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx2")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BloodStatus {
    Active { abi: u32, path: PathBuf },
    DisabledByEnv,
    UnsupportedCpu,
    NotFound { has_embedded: bool },
}
const INITIAL_BUF_BYTES: usize = 64 * 1024;
const MAX_BLOOD_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
const MAX_CACHE_ENTRIES: usize = 64;
const MAX_CACHED_ENTRY_BYTES: usize = 2 * 1024 * 1024;
const CACHE_TTL: Duration = Duration::from_secs(30);

pub(crate) const ST_FLAG_BRANCH: u32 = 1;
pub(crate) const ST_FLAG_SHORT_REL: u32 = 2;
pub(crate) const ST_FLAG_UNTRACKED_NO: u32 = 4;
pub(crate) const ST_FLAG_UNTRACKED_ALL: u32 = 8;
pub(crate) const ST_FLAG_IGNORED: u32 = 16;
pub(crate) const ST_FLAG_NUL: u32 = 32;

pub(crate) const DF_MODE_NAME_ONLY: u32 = 0;
pub(crate) const DF_MODE_NAME_STATUS: u32 = 1;
pub(crate) const DF_MODE_STAT: u32 = 2;
pub(crate) const DF_MODE_PATCH: u32 = 3;
pub(crate) const DF_TARGET_CACHED: u32 = 0x10;
pub(crate) const DF_TARGET_TREES: u32 = 0x20;

pub(crate) const LOG_FLAG_FIRST_PARENT: u32 = 1;

pub(crate) const JSON_Q_LENGTH: u32 = 1;
pub(crate) const JSON_Q_KEYS_LENGTH: u32 = 2;
pub(crate) const JSON_Q_TYPE: u32 = 3;
pub(crate) const JSON_FLAG_RAW: u32 = 0x10;

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *const c_void;
}

type FnAbiVersion = unsafe extern "C" fn() -> u32;
type FnThreadEnter = unsafe extern "C" fn() -> i32;
type FnThreadLeave = unsafe extern "C" fn();
type FnLastTrapCode = unsafe extern "C" fn() -> i32;
type FnGitLsFiles = unsafe extern "C" fn(*const u8, usize, u32, *mut u8, usize, *mut u64) -> i32;
type FnGitStatus = unsafe extern "C" fn(*const u8, usize, u32, *mut u8, usize, *mut u64) -> i32;
type FnGitDiff = unsafe extern "C" fn(
    *const u8,
    usize,
    *const u8,
    usize,
    *const u8,
    usize,
    u32,
    *mut u8,
    usize,
    *mut u64,
) -> i32;
type FnGitRevParse =
    unsafe extern "C" fn(*const u8, usize, *const u8, usize, u32, *mut u8, usize, *mut u64) -> i32;
type FnGitLogOneline = unsafe extern "C" fn(
    *const u8,
    usize,
    *const u8,
    usize,
    u32,
    u32,
    u32,
    *mut u8,
    usize,
    *mut u64,
) -> i32;
type FnJsonQueryFile =
    unsafe extern "C" fn(*const u8, usize, u32, *mut u8, usize, *mut u64) -> i32;

type FnWc = unsafe extern "C" fn(
    *const u8, usize, u32, *mut u32, *mut u64, *mut u64, *mut u64, *mut u64, *mut u64,
) -> u64;

struct BloodLib {
    wc: Option<FnWc>,
    _module: usize,
    dll_path: PathBuf,
    abi_version: u32,
    thread_enter: FnThreadEnter,
    thread_leave: FnThreadLeave,
    last_trap_code: FnLastTrapCode,
    git_ls_files: FnGitLsFiles,
    git_status: FnGitStatus,
    git_diff: FnGitDiff,
    git_rev_parse: FnGitRevParse,
    git_log_oneline: FnGitLogOneline,
    json_query_file: FnJsonQueryFile,
}

struct ThreadGuard {
    leave: FnThreadLeave,
}

impl Drop for ThreadGuard {
    fn drop(&mut self) {
        unsafe { (self.leave)() };
    }
}

thread_local! {
    static BLOOD_THREAD_GUARD: RefCell<Option<ThreadGuard>> = const { RefCell::new(None) };
    static BLOOD_SCRATCH_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn candidate_dll_paths() -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(8);
    if let Ok(explicit) = std::env::var("FASTSH_BLOOD_DLL") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            out.push(PathBuf::from(trimmed));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push(dir.join("fastsh_blood.dll"));
            out.push(dir.join("fastsh_blood-windows-x86_64.dll"));
            // Dev / cargo test layout (target/debug/build/fastsh/<hash>/out -> repo_root/blood_accel)
            let mut ancestor = dir;
            for _ in 0..8 {
                let dev = ancestor.join("blood_accel").join("fastsh_blood.dll");
                if !out.contains(&dev) {
                    out.push(dev);
                }
                match ancestor.parent() {
                    Some(p) => ancestor = p,
                    None => break,
                }
            }
        }
    }
    #[cfg(test)]
    {
        let manifest_dev = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("blood_accel")
            .join("fastsh_blood.dll");
        if !out.contains(&manifest_dev) {
            out.push(manifest_dev);
        }
    }
    out
}

unsafe fn load_sym<T: Copy>(module: *mut c_void, name: &'static [u8]) -> Option<T> {
    debug_assert!(name.ends_with(b"\0"));
    let ptr = GetProcAddress(module, name.as_ptr());
    if ptr.is_null() {
        return None;
    }
    Some(std::mem::transmute_copy::<*const c_void, T>(&ptr))
}

fn load_blood_lib() -> Option<BloodLib> {
    if env_truthy_global("FASTSH_NO_BLOOD") || !cpu_supports_blood() {
        return None;
    }
    for path in candidate_dll_paths() {
        if !path.is_file() {
            continue;
        }
        let wide = to_wide_null(path.as_os_str());
        let module = unsafe { LoadLibraryW(wide.as_ptr()) };
        if module.is_null() {
            continue;
        }
        unsafe {
            let Some(abi_fn) = load_sym::<FnAbiVersion>(module, b"fastsh_blood_abi_version\0")
            else {
                continue;
            };
            let Some(thread_enter) = load_sym::<FnThreadEnter>(module, b"blood_thread_enter\0")
            else {
                continue;
            };
            let Some(thread_leave) = load_sym::<FnThreadLeave>(module, b"blood_thread_leave\0")
            else {
                continue;
            };
            let Some(last_trap_code) =
                load_sym::<FnLastTrapCode>(module, b"blood_last_trap_code\0")
            else {
                continue;
            };
            let Some(git_ls_files) =
                load_sym::<FnGitLsFiles>(module, b"fastsh_blood_git_ls_files\0")
            else {
                continue;
            };
            let Some(git_status) = load_sym::<FnGitStatus>(module, b"fastsh_blood_git_status\0")
            else {
                continue;
            };
            let Some(git_diff) = load_sym::<FnGitDiff>(module, b"fastsh_blood_git_diff\0") else {
                continue;
            };
            let Some(git_rev_parse) =
                load_sym::<FnGitRevParse>(module, b"fastsh_blood_git_rev_parse\0")
            else {
                continue;
            };
            let Some(git_log_oneline) =
                load_sym::<FnGitLogOneline>(module, b"fastsh_blood_git_log_oneline\0")
            else {
                continue;
            };
            let Some(json_query_file) =
                load_sym::<FnJsonQueryFile>(module, b"fastsh_blood_json_query_file\0")
            else {
                continue;
            };

            let ver = abi_fn();
            if ver != EXPECTED_ABI_VERSION {
                continue;
            }
            return Some(BloodLib {
                wc: load_sym(module, b"fastsh_blood_wc\0"),
                _module: module as usize,
                dll_path: path,
                abi_version: ver,
                thread_enter,
                thread_leave,
                last_trap_code,
                git_ls_files,
                git_status,
                git_diff,
                git_rev_parse,
                git_log_oneline,
                json_query_file,
            });
        }
    }
    None
}

#[derive(Default)]
pub(crate) struct WcChunk {
    pub consumed: usize,
    pub in_word: u32,
    pub column: u64,
    pub lines: u64,
    pub words: u64,
    pub chars: u64,
    pub longest: u64,
}

pub(crate) fn try_wc(data: &[u8], flags: u32, in_word: bool, column: usize) -> Option<WcChunk> {
    let lib = global_lib()?;
    let count = lib.wc?;
    if !ensure_thread_attached(lib) {
        return None;
    }
    // Keep results private until the runtime confirms the whole call succeeded.
    let mut part = WcChunk {
        in_word: in_word.into(),
        column: column as u64,
        ..Default::default()
    };
    unsafe {
        part.consumed = count(
            data.as_ptr(), data.len(), flags, &mut part.in_word, &mut part.column,
            &mut part.lines, &mut part.words, &mut part.chars, &mut part.longest,
        ) as usize;
        if (lib.last_trap_code)() != 0 || data.len().checked_sub(part.consumed)? > 3 {
            return None;
        }
    }
    Some(part)
}

fn global_lib() -> Option<&'static BloodLib> {
    static LIB: OnceLock<Option<BloodLib>> = OnceLock::new();
    LIB.get_or_init(load_blood_lib).as_ref()
}

fn env_truthy_global(key: &str) -> bool {
    std::env::var(key)
        .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
        .unwrap_or(false)
}

fn env_truthy(env: &HashMap<OsString, OsString>, key: &str) -> bool {
    env.iter().any(|(k, v)| {
        k.to_string_lossy().eq_ignore_ascii_case(key)
            && matches!(
                v.to_string_lossy().trim(),
                "1" | "true" | "TRUE" | "yes" | "YES"
            )
    }) || env_truthy_global(key)
}

pub(crate) fn is_disabled(env: &HashMap<OsString, OsString>) -> bool {
    env_truthy(env, "FASTSH_NO_BLOOD")
}

fn is_cache_disabled(env: &HashMap<OsString, OsString>) -> bool {
    env_truthy(env, "FASTSH_NO_GIT_CACHE")
}

/// Returns `(abi_version, dll_path)` if `fastsh_blood.dll` is loaded and active.
#[allow(dead_code)]
pub(crate) fn status_info() -> Option<(u32, &'static Path)> {
    let lib = global_lib()?;
    Some((lib.abi_version, lib.dll_path.as_path()))
}

/// Returns structured diagnostic status for `fastsh doctor`.
pub(crate) fn status_detail() -> BloodStatus {
    if env_truthy_global("FASTSH_NO_BLOOD") {
        return BloodStatus::DisabledByEnv;
    }
    if !cpu_supports_blood() {
        return BloodStatus::UnsupportedCpu;
    }
    match global_lib() {
        Some(lib) => BloodStatus::Active {
            abi: lib.abi_version,
            path: lib.dll_path.clone(),
        },
        None => BloodStatus::NotFound {
            has_embedded: embedded_dll_bytes().is_some(),
        },
    }
}

fn ensure_thread_attached(lib: &BloodLib) -> bool {
    BLOOD_THREAD_GUARD.with(|cell| {
        let mut guard = cell.borrow_mut();
        if guard.is_none() {
            let rc = unsafe { (lib.thread_enter)() };
            if rc != 0 {
                return false;
            }
            *guard = Some(ThreadGuard {
                leave: lib.thread_leave,
            });
        }
        true
    })
}

/// Executes a Blood FFI call with automatic thread-local scratch buffer sizing (`-2` retry)
/// and post-call trap verification (`blood_last_trap_code() == 0`).
fn invoke_with_buf<F>(lib: &BloodLib, max_bytes: usize, mut f: F) -> Option<(Vec<u8>, u64)>
where
    F: FnMut(*mut u8, usize, *mut u64) -> i32,
{
    if !ensure_thread_attached(lib) {
        return None;
    }
    BLOOD_SCRATCH_BUF.with(|cell| {
        let mut scratch = cell.borrow_mut();
        if scratch.len() < INITIAL_BUF_BYTES {
            scratch.resize(INITIAL_BUF_BYTES, 0);
        }
        let mut out_len: u64 = 0;
        let mut rc = f(scratch.as_mut_ptr(), scratch.len(), &mut out_len);
        if unsafe { (lib.last_trap_code)() } != 0 {
            return None;
        }
        if rc == -2 {
            let need = usize::try_from(out_len).ok()?;
            if need == 0 || need > MAX_BLOOD_OUTPUT_BYTES {
                return None;
            }
            scratch.resize(need, 0);
            out_len = 0;
            rc = f(scratch.as_mut_ptr(), scratch.len(), &mut out_len);
            if unsafe { (lib.last_trap_code)() } != 0 {
                return None;
            }
        }
        if rc != 0 {
            return None;
        }
        let n = usize::try_from(out_len).ok()?;
        if n > scratch.len() {
            return None;
        }
        let keep = n.min(max_bytes);
        let dropped = (n - keep) as u64;
        let result = scratch[..keep].to_vec();
        // Keep scratch bounded so one large ls-files doesn't pin tens of MB per thread forever.
        if scratch.len() > 1024 * 1024 {
            scratch.truncate(INITIAL_BUF_BYTES);
            scratch.shrink_to_fit();
        }
        Some((result, dropped))
    })
}

fn clean_utf8_path(p: &Path) -> Option<String> {
    let s = p.to_str()?;
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        Some(format!(r"\\{unc}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        Some(rest.to_string())
    } else {
        Some(s.to_string())
    }
}

// -----------------------------------------------------------------------------
// Watcher-validated + .git-metadata-validated in-memory Git result cache
// -----------------------------------------------------------------------------

type StatSig = Option<(u64, Option<u128>)>;

fn stat_sig(path: &Path) -> StatSig {
    fast_stat_path(path).map(|(len, mt, _)| (len, mt))
}

#[derive(Clone, PartialEq, Eq)]
struct GitMetaStamp {
    config_generation: u64,
    head_bytes: Vec<u8>,
    index_sig: StatSig,
    config_sig: StatSig,
    packed_refs_sig: StatSig,
    branch_ref_sig: StatSig,
    pack_dir_sig: StatSig,
    extra_ref_sig: StatSig,
}

fn capture_git_meta_stamp(repo: &GitRepoDirs, include_remotes_dir: bool) -> Option<GitMetaStamp> {
    let head_bytes = std::fs::read(repo.git_dir.join("HEAD")).ok()?;
    if head_bytes.len() > 1024 {
        return None;
    }
    let head_str = std::str::from_utf8(&head_bytes).ok()?.trim();
    let branch_ref_sig = if let Some(target) = head_str.strip_prefix("ref:") {
        let rel = target.trim();
        let ref_path = repo.common_dir_for_ref(rel);
        stat_sig(&ref_path)
    } else {
        None
    };
    let index_sig = stat_sig(&repo.git_dir.join("index"));
    let config_sig = repo
        .config_sig
        .unwrap_or_else(|| stat_sig(&repo.common_git_dir.join("config")));
    let packed_refs_sig = stat_sig(&repo.common_git_dir.join("packed-refs"));
    let pack_dir_sig = stat_sig(&repo.common_git_dir.join("objects").join("pack"));
    let extra_ref_sig = if include_remotes_dir {
        stat_sig(&repo.common_git_dir.join("refs").join("remotes"))
    } else {
        None
    };
    Some(GitMetaStamp {
        config_generation: repo.config_generation,
        head_bytes,
        index_sig,
        config_sig,
        packed_refs_sig,
        branch_ref_sig,
        pack_dir_sig,
        extra_ref_sig,
    })
}

impl GitRepoDirs {
    fn common_dir_for_ref(&self, rel: &str) -> PathBuf {
        let mut p = self.common_git_dir.clone();
        for seg in rel.split('/') {
            if !seg.is_empty() {
                p.push(seg);
            }
        }
        p
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum CacheQueryKey {
    LsFiles { cwd: PathBuf, nul_sep: bool },
    Status { cwd: PathBuf, flags: u32 },
    Diff {
        cwd: PathBuf,
        rev_a: String,
        rev_b: String,
        flags: u32,
    },
    RevParse {
        git_dir: PathBuf,
        rev: String,
        short_len: u32,
    },
    LogOneline {
        git_dir: PathBuf,
        rev: String,
        limit: u32,
        short_len: u32,
        flags: u32,
    },
}

struct CachedGitEntry {
    git_dir: PathBuf,
    common_git_dir: PathBuf,
    meta: GitMetaStamp,
    watcher: Option<(Arc<DirWatcher>, u64, u64)>,
    stdout: Arc<Vec<u8>>,
    created: Instant,
}

struct BloodGitCache {
    entries: RwLock<HashMap<CacheQueryKey, CachedGitEntry>>,
}

impl BloodGitCache {
    fn new() -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
        }
    }

    fn lookup(
        &self,
        key: &CacheQueryKey,
        repo: &GitRepoDirs,
        needs_worktree_watch: bool,
        include_remotes_dir: bool,
        max_pipe_bytes: usize,
    ) -> Option<(Vec<u8>, u64)> {
        let meta = capture_git_meta_stamp(repo, include_remotes_dir)?;
        let guard = self.entries.read();
        let entry = guard.get(key)?;
        if entry.created.elapsed() > CACHE_TTL || entry.meta != meta {
            return None;
        }
        if needs_worktree_watch {
            let (ref dw, pre_reset, pre_mut) = entry.watcher.as_ref()?;
            if !dw.is_unchanged(*pre_reset, *pre_mut) {
                return None;
            }
        } else if let Some((ref dw, pre_reset, pre_mut)) = entry.watcher {
            if !dw.is_unchanged(pre_reset, pre_mut) {
                return None;
            }
        }
        let full = &entry.stdout;
        let keep = full.len().min(max_pipe_bytes);
        let dropped = (full.len() - keep) as u64;
        Some((full[..keep].to_vec(), dropped))
    }

    fn insert(
        &self,
        key: CacheQueryKey,
        repo: &GitRepoDirs,
        meta: GitMetaStamp,
        watcher: Option<(Arc<DirWatcher>, u64, u64)>,
        stdout: Vec<u8>,
    ) {
        if stdout.len() > MAX_CACHED_ENTRY_BYTES {
            return;
        }
        // Re-verify watcher hasn't mutated during the scan before publishing to cache.
        if let Some((ref dw, pre_reset, pre_mut)) = watcher {
            if !dw.is_unchanged(pre_reset, pre_mut) {
                return;
            }
        }
        let mut guard = self.entries.write();
        if guard.len() >= MAX_CACHE_ENTRIES {
            let now = Instant::now();
            guard.retain(|_, v| now.duration_since(v.created) <= CACHE_TTL);
            if guard.len() >= MAX_CACHE_ENTRIES {
                if let Some(oldest) = guard
                    .iter()
                    .min_by_key(|(_, v)| v.created)
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&oldest);
                }
            }
        }
        guard.insert(
            key,
            CachedGitEntry {
                git_dir: repo.git_dir.clone(),
                common_git_dir: repo.common_git_dir.clone(),
                meta,
                watcher,
                stdout: Arc::new(stdout),
                created: Instant::now(),
            },
        );
    }

    fn evict_repo(&self, git_dir: &Path, common_git_dir: &Path) {
        let mut guard = self.entries.write();
        guard.retain(|_, v| v.git_dir != git_dir && v.common_git_dir != common_git_dir);
    }

    #[cfg(test)]
    fn clear_all(&self) {
        self.entries.write().clear();
    }
}

fn global_cache() -> &'static BloodGitCache {
    static CACHE: OnceLock<BloodGitCache> = OnceLock::new();
    CACHE.get_or_init(BloodGitCache::new)
}

pub(crate) fn evict_repo(git_dir: &Path, common_git_dir: &Path) {
    global_cache().evict_repo(git_dir, common_git_dir);
}

#[cfg(test)]
pub(crate) fn clear_cache_for_tests() {
    global_cache().clear_all();
}

fn attach_worktree_watcher(repo: &GitRepoDirs) -> Option<(Arc<DirWatcher>, u64, u64)> {
    let wc = workspace_cache::global();
    if !wc.is_enabled() {
        return None;
    }
    let (dw, _) = wc.begin_watched_walk(&repo.worktree_root)?;
    if !dw.is_active() {
        return None;
    }
    let (pre_reset, pre_mut) = dw.snapshot_epochs();
    Some((dw, pre_reset, pre_mut))
}

fn rev_is_head_relative(rev: &str) -> bool {
    rev.is_empty()
        || rev == "HEAD"
        || rev.starts_with("HEAD~")
        || rev.starts_with("HEAD^")
        || (rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit()))
}

// -----------------------------------------------------------------------------
// High-level Blood-accelerated Git entrypoints called by `git_pool.rs`
// -----------------------------------------------------------------------------

pub(crate) fn try_ls_files(
    cwd: &Path,
    repo: &GitRepoDirs,
    nul_sep: bool,
    env: &HashMap<OsString, OsString>,
    max_pipe_bytes: usize,
) -> Option<(Vec<u8>, u64)> {
    if is_disabled(env) {
        return None;
    }
    let lib = global_lib()?;
    let cache_on = !is_cache_disabled(env);
    let key = CacheQueryKey::LsFiles {
        cwd: cwd.to_path_buf(),
        nul_sep,
    };
    if cache_on {
        if let Some(hit) = global_cache().lookup(&key, repo, false, false, max_pipe_bytes) {
            return Some(hit);
        }
    }

    let pre_meta = if cache_on {
        capture_git_meta_stamp(repo, false)
    } else {
        None
    };
    let cwd_s = clean_utf8_path(cwd)?;
    let flags = u32::from(nul_sep);
    let (bytes, dropped) = invoke_with_buf(lib, max_pipe_bytes, |ptr, cap, out_len| unsafe {
        (lib.git_ls_files)(cwd_s.as_ptr(), cwd_s.len(), flags, ptr, cap, out_len)
    })?;

    if cache_on && dropped == 0 {
        if let (Some(m0), Some(m1)) = (pre_meta, capture_git_meta_stamp(repo, false)) {
            if m0 == m1 {
                global_cache().insert(key, repo, m1, None, bytes.clone());
            }
        }
    }
    Some((bytes, dropped))
}

pub(crate) fn try_status(
    cwd: &Path,
    repo: &GitRepoDirs,
    flags: u32,
    env: &HashMap<OsString, OsString>,
    max_pipe_bytes: usize,
) -> Option<(Vec<u8>, u64)> {
    if is_disabled(env) {
        return None;
    }
    let lib = global_lib()?;
    let cache_on = !is_cache_disabled(env);
    let include_remotes = (flags & ST_FLAG_BRANCH) != 0;
    let key = CacheQueryKey::Status {
        cwd: cwd.to_path_buf(),
        flags,
    };
    if cache_on {
        if let Some(hit) = global_cache().lookup(&key, repo, true, include_remotes, max_pipe_bytes)
        {
            return Some(hit);
        }
    }

    let pre_watcher = if cache_on {
        attach_worktree_watcher(repo)
    } else {
        None
    };
    let pre_meta = if cache_on {
        capture_git_meta_stamp(repo, include_remotes)
    } else {
        None
    };

    let cwd_s = clean_utf8_path(cwd)?;
    let (bytes, dropped) = invoke_with_buf(lib, max_pipe_bytes, |ptr, cap, out_len| unsafe {
        (lib.git_status)(cwd_s.as_ptr(), cwd_s.len(), flags, ptr, cap, out_len)
    })?;

    if cache_on && dropped == 0 {
        if let (Some(w), Some(m0), Some(m1)) = (
            pre_watcher,
            pre_meta,
            capture_git_meta_stamp(repo, include_remotes),
        ) {
            if m0 == m1 {
                global_cache().insert(key, repo, m1, Some(w), bytes.clone());
            }
        }
    }
    Some((bytes, dropped))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn try_diff(
    cwd: &Path,
    repo: &GitRepoDirs,
    rev_a: &str,
    rev_b: &str,
    flags: u32,
    env: &HashMap<OsString, OsString>,
    max_pipe_bytes: usize,
) -> Option<(Vec<u8>, u64)> {
    if is_disabled(env) {
        return None;
    }
    let lib = global_lib()?;
    let is_trees = (flags & DF_TARGET_TREES) != 0;
    let is_cached = (flags & DF_TARGET_CACHED) != 0;
    let needs_worktree = !is_trees && !is_cached;
    // Arbitrary branch/tag names outside HEAD require watching `.git/` too; skip caching those
    // unless a worktree watcher covers `.git/` (normal non-linked repo).
    let refs_head_only = rev_is_head_relative(rev_a) && rev_is_head_relative(rev_b);
    let cache_on = !is_cache_disabled(env) && (needs_worktree || refs_head_only);

    let key = CacheQueryKey::Diff {
        cwd: cwd.to_path_buf(),
        rev_a: rev_a.to_string(),
        rev_b: rev_b.to_string(),
        flags,
    };
    if cache_on {
        if let Some(hit) = global_cache().lookup(&key, repo, needs_worktree, false, max_pipe_bytes)
        {
            return Some(hit);
        }
    }

    let pre_watcher = if cache_on && needs_worktree {
        attach_worktree_watcher(repo)
    } else {
        None
    };
    let pre_meta = if cache_on {
        capture_git_meta_stamp(repo, false)
    } else {
        None
    };

    let cwd_s = clean_utf8_path(cwd)?;
    let (bytes, dropped) = invoke_with_buf(lib, max_pipe_bytes, |ptr, cap, out_len| unsafe {
        (lib.git_diff)(
            cwd_s.as_ptr(),
            cwd_s.len(),
            rev_a.as_ptr(),
            rev_a.len(),
            rev_b.as_ptr(),
            rev_b.len(),
            flags,
            ptr,
            cap,
            out_len,
        )
    })?;

    if cache_on && dropped == 0 {
        if let (Some(m0), Some(m1)) = (pre_meta, capture_git_meta_stamp(repo, false)) {
            if m0 == m1 && (!needs_worktree || pre_watcher.is_some()) {
                global_cache().insert(key, repo, m1, pre_watcher, bytes.clone());
            }
        }
    }
    Some((bytes, dropped))
}

pub(crate) fn try_rev_parse(
    cwd: &Path,
    repo: &GitRepoDirs,
    rev: &str,
    short_len: u32,
    env: &HashMap<OsString, OsString>,
    max_pipe_bytes: usize,
) -> Option<(Vec<u8>, u64)> {
    if is_disabled(env) {
        return None;
    }
    let lib = global_lib()?;
    let cache_on = !is_cache_disabled(env) && rev_is_head_relative(rev);
    let key = CacheQueryKey::RevParse {
        git_dir: repo.git_dir.clone(),
        rev: rev.to_string(),
        short_len,
    };
    if cache_on {
        if let Some(hit) = global_cache().lookup(&key, repo, false, false, max_pipe_bytes) {
            return Some(hit);
        }
    }

    let pre_meta = if cache_on {
        capture_git_meta_stamp(repo, false)
    } else {
        None
    };
    let cwd_s = clean_utf8_path(cwd)?;
    let (bytes, dropped) = invoke_with_buf(lib, max_pipe_bytes, |ptr, cap, out_len| unsafe {
        (lib.git_rev_parse)(
            cwd_s.as_ptr(),
            cwd_s.len(),
            rev.as_ptr(),
            rev.len(),
            short_len,
            ptr,
            cap,
            out_len,
        )
    })?;

    if cache_on && dropped == 0 {
        if let (Some(m0), Some(m1)) = (pre_meta, capture_git_meta_stamp(repo, false)) {
            if m0 == m1 {
                global_cache().insert(key, repo, m1, None, bytes.clone());
            }
        }
    }
    Some((bytes, dropped))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn try_log_oneline(
    cwd: &Path,
    repo: &GitRepoDirs,
    rev: &str,
    limit: u32,
    short_len: u32,
    first_parent: bool,
    env: &HashMap<OsString, OsString>,
    max_pipe_bytes: usize,
) -> Option<(Vec<u8>, u64)> {
    if is_disabled(env) {
        return None;
    }
    let lib = global_lib()?;
    let cache_on = !is_cache_disabled(env) && rev_is_head_relative(rev);
    let flags = if first_parent {
        LOG_FLAG_FIRST_PARENT
    } else {
        0
    };
    let key = CacheQueryKey::LogOneline {
        git_dir: repo.git_dir.clone(),
        rev: rev.to_string(),
        limit,
        short_len,
        flags,
    };
    if cache_on {
        if let Some(hit) = global_cache().lookup(&key, repo, false, false, max_pipe_bytes) {
            return Some(hit);
        }
    }

    let pre_meta = if cache_on {
        capture_git_meta_stamp(repo, false)
    } else {
        None
    };
    let cwd_s = clean_utf8_path(cwd)?;
    let (bytes, dropped) = invoke_with_buf(lib, max_pipe_bytes, |ptr, cap, out_len| unsafe {
        (lib.git_log_oneline)(
            cwd_s.as_ptr(),
            cwd_s.len(),
            rev.as_ptr(),
            rev.len(),
            limit,
            short_len,
            flags,
            ptr,
            cap,
            out_len,
        )
    })?;

    if cache_on && dropped == 0 {
        if let (Some(m0), Some(m1)) = (pre_meta, capture_git_meta_stamp(repo, false)) {
            if m0 == m1 {
                global_cache().insert(key, repo, m1, None, bytes.clone());
            }
        }
    }
    Some((bytes, dropped))
}

/// Non-blocking cache-only lookup for inline direct-dispatch in `exec.rs` (zero `spawn_blocking`).
pub(crate) fn try_cached_ls_files(
    cwd: &Path,
    repo: &GitRepoDirs,
    nul_sep: bool,
    env: &HashMap<OsString, OsString>,
    max_pipe_bytes: usize,
) -> Option<(Vec<u8>, u64)> {
    if is_disabled(env) || is_cache_disabled(env) || global_lib().is_none() {
        return None;
    }
    let key = CacheQueryKey::LsFiles {
        cwd: cwd.to_path_buf(),
        nul_sep,
    };
    global_cache().lookup(&key, repo, false, false, max_pipe_bytes)
}

pub(crate) fn try_cached_status(
    cwd: &Path,
    repo: &GitRepoDirs,
    flags: u32,
    env: &HashMap<OsString, OsString>,
    max_pipe_bytes: usize,
) -> Option<(Vec<u8>, u64)> {
    if is_disabled(env) || is_cache_disabled(env) || global_lib().is_none() {
        return None;
    }
    let include_remotes = (flags & ST_FLAG_BRANCH) != 0;
    let key = CacheQueryKey::Status {
        cwd: cwd.to_path_buf(),
        flags,
    };
    global_cache().lookup(&key, repo, true, include_remotes, max_pipe_bytes)
}

pub(crate) fn try_cached_diff(
    cwd: &Path,
    repo: &GitRepoDirs,
    rev_a: &str,
    rev_b: &str,
    flags: u32,
    env: &HashMap<OsString, OsString>,
    max_pipe_bytes: usize,
) -> Option<(Vec<u8>, u64)> {
    if is_disabled(env) || is_cache_disabled(env) || global_lib().is_none() {
        return None;
    }
    let is_trees = (flags & DF_TARGET_TREES) != 0;
    let is_cached = (flags & DF_TARGET_CACHED) != 0;
    let needs_worktree = !is_trees && !is_cached;
    let key = CacheQueryKey::Diff {
        cwd: cwd.to_path_buf(),
        rev_a: rev_a.to_string(),
        rev_b: rev_b.to_string(),
        flags,
    };
    global_cache().lookup(&key, repo, needs_worktree, false, max_pipe_bytes)
}

pub(crate) fn try_cached_rev_parse(
    repo: &GitRepoDirs,
    rev: &str,
    short_len: u32,
    env: &HashMap<OsString, OsString>,
    max_pipe_bytes: usize,
) -> Option<(Vec<u8>, u64)> {
    if is_disabled(env) || is_cache_disabled(env) || global_lib().is_none() {
        return None;
    }
    let key = CacheQueryKey::RevParse {
        git_dir: repo.git_dir.clone(),
        rev: rev.to_string(),
        short_len,
    };
    global_cache().lookup(&key, repo, false, false, max_pipe_bytes)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn try_cached_log_oneline(
    repo: &GitRepoDirs,
    rev: &str,
    limit: u32,
    short_len: u32,
    first_parent: bool,
    env: &HashMap<OsString, OsString>,
    max_pipe_bytes: usize,
) -> Option<(Vec<u8>, u64)> {
    if is_disabled(env) || is_cache_disabled(env) || global_lib().is_none() {
        return None;
    }
    let flags = if first_parent {
        LOG_FLAG_FIRST_PARENT
    } else {
        0
    };
    let key = CacheQueryKey::LogOneline {
        git_dir: repo.git_dir.clone(),
        rev: rev.to_string(),
        limit,
        short_len,
        flags,
    };
    global_cache().lookup(&key, repo, false, false, max_pipe_bytes)
}

/// Evaluates `length`, `keys | length`, or `type` on a JSON file via Blood's AVX2 SIMD
/// zero-DOM streaming scanner (`fastsh_blood_json_query_file`).
pub(crate) fn try_json_query_file(
    path: &Path,
    mode: u32,
    raw_out: bool,
    env: Option<&HashMap<OsString, OsString>>,
) -> Option<String> {
    if env.is_some_and(is_disabled) || env_truthy_global("FASTSH_NO_BLOOD") {
        return None;
    }
    let lib = global_lib()?;
    let path_s = clean_utf8_path(path)?;
    let flags = (mode & 0x0F) | if raw_out { JSON_FLAG_RAW } else { 0 };
    let (bytes, dropped) = invoke_with_buf(lib, 4096, |ptr, cap, out_len| unsafe {
        (lib.json_query_file)(path_s.as_ptr(), path_s.len(), flags, ptr, cap, out_len)
    })?;
    if dropped > 0 {
        return None;
    }
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    use std::sync::atomic::AtomicBool;
    use windows_sys::Win32::System::Threading::DETACHED_PROCESS;

    use crate::git_pool::try_run_pooled_git;
    use crate::runner_win::{cached_process_env, resolve_executable};

    fn os_args(parts: &[&str]) -> Vec<OsString> {
        parts.iter().map(OsString::from).collect()
    }

    #[test]
    fn blood_accel_matches_git_byte_for_byte_and_invalidates_on_edit() {
        let Some((abi, _)) = status_info() else {
            // CI environments without Blood DLL built skip gracefully.
            return;
        };
        assert_eq!(abi, EXPECTED_ABI_VERSION);

        let env = cached_process_env();
        let Ok(git) = resolve_executable(OsStr::new("git"), Path::new("."), &env) else {
            return;
        };

        let base = std::env::temp_dir().join(format!(
            "fastsh_blood_parity_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("sub")).unwrap();

        let run_git = |dir: &Path, args: &[&str]| -> Vec<u8> {
            let out = Command::new(&git)
                .args(args)
                .current_dir(dir)
                .creation_flags(DETACHED_PROCESS)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            out.stdout
        };

        run_git(&base, &["init", "-q"]);
        run_git(&base, &["config", "user.name", "BloodParity"]);
        run_git(&base, &["config", "user.email", "blood@test.local"]);
        run_git(&base, &["config", "core.autocrlf", "false"]);
        run_git(&base, &["config", "core.excludesfile", ""]);
        std::fs::write(base.join(".gitignore"), b"*.tmp\nignored_dir/\n").unwrap();
        std::fs::write(base.join("alpha.txt"), b"line1\nline2\nline3\n").unwrap();
        std::fs::write(base.join("sub").join("beta.rs"), b"fn a() {}\n").unwrap();
        run_git(&base, &["add", "."]);
        run_git(&base, &["commit", "-q", "-m", "initial commit"]);

        std::fs::write(
            base.join("alpha.txt"),
            b"line1\nline2_mod\nline3\nline4\n",
        )
        .unwrap();
        std::fs::write(base.join("gamma.txt"), b"new file\n").unwrap();
        run_git(&base, &["add", "."]);
        run_git(&base, &["commit", "-q", "-m", "second commit"]);

        let abort = AtomicBool::new(false);
        let check_parity = |dir: &Path, args: &[&str]| {
            let expected = run_git(dir, args);
            let res = try_run_pooled_git(
                &git,
                &os_args(args),
                dir,
                &env,
                None,
                &abort,
                4 * 1024 * 1024,
                None,
            )
            .unwrap_or_else(|| {
                panic!(
                    "expected blood/pool hit for git {:?} (git={:?}, dir={:?})",
                    args, git, dir
                )
            });
            assert_eq!(
                res.stdout,
                expected,
                "parity mismatch for git {:?}\n  got:  {:?}\n  real: {:?}",
                args,
                String::from_utf8_lossy(&res.stdout),
                String::from_utf8_lossy(&expected)
            );
        };

        // 1. Clean repo queries
        check_parity(&base, &["ls-files"]);
        check_parity(&base, &["ls-files", "-z"]);
        check_parity(&base.join("sub"), &["ls-files"]);
        check_parity(&base, &["status", "--porcelain"]);
        check_parity(&base, &["status", "--porcelain=v1"]);
        check_parity(&base, &["status", "-sb"]);
        check_parity(&base, &["status", "-s", "-uno"]);
        check_parity(&base, &["diff"]);
        check_parity(&base, &["diff", "--cached"]);
        check_parity(&base, &["diff", "--name-only", "HEAD~1", "HEAD"]);
        check_parity(&base, &["diff", "--name-status", "HEAD~1", "HEAD"]);
        check_parity(&base, &["diff", "--stat", "HEAD~1", "HEAD"]);
        check_parity(&base, &["rev-parse", "HEAD"]);
        check_parity(&base, &["rev-parse", "--short", "HEAD"]);
        check_parity(&base, &["log", "-n", "2", "--oneline"]);

        // 2. Mutate worktree + create untracked & ignored files + stage one file!
        std::fs::write(base.join("alpha.txt"), b"edited_in_worktree\n").unwrap();
        std::fs::write(base.join("untracked.txt"), b"hello\n").unwrap();
        std::fs::write(base.join("skip.tmp"), b"ignored\n").unwrap();
        std::fs::create_dir_all(base.join("ignored_dir")).unwrap();
        std::fs::write(base.join("ignored_dir").join("x.txt"), b"ignored\n").unwrap();
        workspace_cache::global().invalidate_file_mutation(&base.join("alpha.txt"), false);
        workspace_cache::global().invalidate_file_mutation(&base.join("untracked.txt"), true);

        check_parity(&base, &["status", "--porcelain"]);
        check_parity(&base, &["status", "-sb"]);
        check_parity(&base, &["status", "--porcelain", "-uno"]);
        check_parity(&base, &["status", "--porcelain", "--ignored"]);
        check_parity(&base, &["diff", "--name-only"]);
        check_parity(&base, &["diff", "--name-status"]);
        check_parity(&base, &["diff", "--stat"]);

        // 3. Stage a modification and check staged diff + status!
        std::fs::write(base.join("sub").join("beta.rs"), b"fn a() { 1 }\n").unwrap();
        run_git(&base, &["add", "sub/beta.rs"]);
        evict_repo(&base.join(".git"), &base.join(".git"));

        check_parity(&base, &["status", "--porcelain"]);
        check_parity(&base, &["diff", "--cached", "--name-only"]);
        check_parity(&base, &["diff", "--cached", "--name-status"]);
        check_parity(&base, &["diff", "--cached", "--stat"]);

        // 4. Test index.skipHash=true (feature.manyFiles=true) compatibility!
        run_git(&base, &["config", "index.skipHash", "true"]);
        run_git(&base, &["add", "alpha.txt"]);
        clear_cache_for_tests();
        check_parity(&base, &["ls-files"]);
        check_parity(&base, &["status", "--porcelain"]);

        // 5. Test Blood AVX2 streaming JSON query (`keys | length`, `length`, `type`, invalid fallback)
        let jpath = base.join("sample.json");
        std::fs::write(
            &jpath,
            br#"{"k1": [1, 2, {"nested": "long ascii payload exceeding 32 bytes for avx2"}], "k2": false, "k1": 7}"#,
        )
        .unwrap();
        assert_eq!(
            try_json_query_file(&jpath, JSON_Q_KEYS_LENGTH, true, Some(&env)).as_deref(),
            Some("2\n")
        );
        assert_eq!(
            try_json_query_file(&jpath, JSON_Q_LENGTH, false, Some(&env)).as_deref(),
            Some("2\n")
        );
        assert_eq!(
            try_json_query_file(&jpath, JSON_Q_TYPE, true, Some(&env)).as_deref(),
            Some("object\n")
        );
        assert_eq!(
            try_json_query_file(&jpath, JSON_Q_TYPE, false, Some(&env)).as_deref(),
            Some("\"object\"\n")
        );
        let bad_jpath = base.join("bad.json");
        std::fs::write(&bad_jpath, br#"{"k1": 1,}"#).unwrap();
        assert!(try_json_query_file(&bad_jpath, JSON_Q_LENGTH, false, Some(&env)).is_none());

        workspace_cache::global().unwatch_root(&base);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn blood_accel_multithreaded_stress_and_thread_exit() {
        let Some((abi, _)) = status_info() else {
            return;
        };
        assert_eq!(abi, EXPECTED_ABI_VERSION);
        let mut env = cached_process_env();
        env.insert(OsString::from("FASTSH_NO_GIT_CACHE"), OsString::from("1"));
        let repo_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let Some(repo) = crate::git_pool::discover_git_repo(&repo_path) else {
            return;
        };
        for _wave in 0..3 {
            let handles: Vec<_> = (0..12)
                .map(|_| {
                    let p = repo_path.clone();
                    let r = repo.clone();
                    let e = env.clone();
                    std::thread::spawn(move || {
                        for _ in 0..4 {
                            let res = try_ls_files(&p, &r, false, &e, 1024 * 1024);
                            assert!(res.is_some());
                        }
                    })
                })
                .collect();
            for h in handles {
                h.join().expect("blood worker thread panicked");
            }
        }
    }
}
