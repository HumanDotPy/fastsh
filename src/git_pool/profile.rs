//! Operation-specific policy for configuration read from disk. Git parses or
//! validates non-trivial files; we retain only capability flags and file
//! identities, never config values. Per-command `-c` and environment overrides
//! are still checked on every request.
//!
//! Performance design (v3.2.0):
//! - Cold load: on standard Git for Windows / MSYS2 installations, a strict
//!   fail-closed in-process Git INI key scanner parses the small local/user/
//!   system config files in ~0.15 ms instead of spawning `git config` (~40 ms),
//!   falling back to authoritative `git config --null --list --name-only
//!   --show-origin --no-includes` on any unknown layout, oversized file,
//!   active worktree config, or syntax ambiguity/error.
//! - Warm hit: permanent (non-temp, non-symlink) global/system config parent
//!   directories are monitored with Windows `FindFirstChangeNotificationW` +
//!   non-blocking `WaitForMultipleObjects(..., 0)` (~1.5 us across all global
//!   inputs in one syscall), while `.git/config` is statted once and shared
//!   with `BloodGitCache::capture_git_meta_stamp`. Process-default env lookups
//!   avoid per-call env scans, heap allocations, and mutexes.
use super::*;
use std::sync::atomic::AtomicU64;
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::Storage::FileSystem::{
    FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
    GetFileAttributesW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
    FILE_NOTIFY_CHANGE_SIZE, INVALID_FILE_ATTRIBUTES,
};
use windows_sys::Win32::System::Threading::{WaitForMultipleObjects, WaitForSingleObject};

const MAX_NATIVE_CONFIG_BYTES: u64 = 512 * 1024;
const MAX_DIR_TRACKERS: usize = 32;

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct Restrictions {
    layout: bool,
    paths: bool,
    status: bool,
    diff: bool,
    log: bool,
    short: bool,
}

impl Restrictions {
    fn observe(&mut self, key: &str, native_source: bool) {
        // Some settings are interpreted by the native implementation already.
        // These are additional guards for settings it cannot reproduce.
        match key {
            "include.path"
            | "extensions.objectformat"
            | "extensions.refstorage"
            | "core.worktree"
            | "core.sparsecheckout" => *self = Self::all(),
            k if k.starts_with("includeif.") && k.ends_with(".path") => *self = Self::all(),
            "core.quotepath" if !native_source => self.paths = true,
            "core.excludesfile" if !native_source => self.status = true,
            "core.attributesfile" | "core.eol" | "diff.ignoresubmodules" | "diff.renamelimit" => {
                self.status = true;
                self.diff = true;
            }
            "diff.relative"
            | "diff.orderfile"
            | "diff.submodule"
            | "diff.mnemonicprefix"
            | "diff.copies"
            | "diff.srcprefix"
            | "diff.dstprefix" => self.diff = true,
            "color.ui" => {
                self.status = true;
                self.diff = true;
                self.log = true;
            }
            "color.status" => self.status = true,
            "color.diff" | "diff.external" => self.diff = true,
            "i18n.logoutputencoding" | "format.pretty" => self.log = true,
            _ => match classify_git_config_key(key, None) {
                GitConfigKeyEffect::AffectsDiffAndStatus => {
                    self.diff = true;
                    self.status = true;
                }
                GitConfigKeyEffect::AffectsStatusOnly => self.status = true,
                GitConfigKeyEffect::AffectsLogOnly => self.log = true,
                GitConfigKeyEffect::AffectsShortAbbrevOnly => self.short = true,
                _ if key.starts_with("status.") => self.status = true,
                _ if key.starts_with("log.") => self.log = true,
                _ => {}
            },
        }
    }

    fn all() -> Self {
        Self {
            layout: true,
            ..Self::default()
        }
    }

    fn blocks(self, q: &ReadOnlyGitQuery) -> bool {
        use ReadOnlyGitQuery::*;
        if self.layout {
            return true;
        }
        match q {
            LsFiles { .. } => self.paths,
            Status { .. } => self.paths || self.status,
            Diff { .. } => self.paths || self.diff,
            LogOneline { .. } => self.log || self.short,
            RevParse {
                short: Some(None), ..
            } => self.short,
            _ => false,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct EnvPaths {
    home: PathBuf,
    xdg: PathBuf,
    program_data: Option<PathBuf>,
    user_profile: Option<PathBuf>,
}

impl EnvPaths {
    fn default_cached() -> &'static Option<EnvPaths> {
        static DEFAULT: OnceLock<Option<EnvPaths>> = OnceLock::new();
        DEFAULT.get_or_init(|| Self::extract(crate::runner_win::cached_process_env_ref()))
    }

    fn from_env(env: &HashMap<OsString, OsString>) -> Option<Self> {
        if std::ptr::eq(env, crate::runner_win::cached_process_env_ref()) {
            return Self::default_cached().clone();
        }
        Self::extract(env)
    }

    fn matches_default(env: &HashMap<OsString, OsString>) -> bool {
        if std::ptr::eq(env, crate::runner_win::cached_process_env_ref()) {
            return true;
        }
        let Some(def) = Self::default_cached().as_ref() else {
            return false;
        };
        Self::extract(env).as_ref() == Some(def)
    }

    /// Single-pass case-insensitive extraction of `USERPROFILE`, `HOME`, `XDG_CONFIG_HOME`,
    /// and `ProgramData`, failing closed (`None`) on duplicate case-variant keys or non-absolute paths.
    fn extract(env: &HashMap<OsString, OsString>) -> Option<Self> {
        let mut user_profile: Option<&OsString> = None;
        let mut home_raw: Option<&OsString> = None;
        let mut xdg_raw: Option<&OsString> = None;
        let mut program_data: Option<&OsString> = None;
        for (k, v) in env {
            if k.eq_ignore_ascii_case("USERPROFILE") {
                if user_profile.replace(v).is_some() {
                    return None;
                }
            } else if k.eq_ignore_ascii_case("HOME") {
                if home_raw.replace(v).is_some() {
                    return None;
                }
            } else if k.eq_ignore_ascii_case("XDG_CONFIG_HOME") {
                if xdg_raw.replace(v).is_some() {
                    return None;
                }
            } else if k.eq_ignore_ascii_case("ProgramData") && program_data.replace(v).is_some() {
                return None;
            }
        }
        let user_profile = user_profile.map(PathBuf::from);
        let home = home_raw.map(PathBuf::from).or_else(|| user_profile.clone())?;
        let xdg = xdg_raw
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        let program_data = program_data.map(PathBuf::from);
        if !home.is_absolute() || !xdg.is_absolute() {
            return None;
        }
        Some(Self {
            home,
            xdg,
            program_data,
            user_profile,
        })
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Context {
    git: PathBuf,
    dir: PathBuf,
    home: PathBuf,
    xdg: PathBuf,
    program_data: Option<PathBuf>,
    user_profile: Option<PathBuf>,
}

impl Context {
    fn new(git: &Path, repo: &GitRepoDirs, env: &HashMap<OsString, OsString>) -> Option<Self> {
        let ep = EnvPaths::from_env(env)?;
        Some(Self {
            git: strip_verbatim_prefix(git),
            dir: repo.git_dir.clone(),
            home: ep.home,
            xdg: ep.xdg,
            program_data: ep.program_data,
            user_profile: ep.user_profile,
        })
    }

    /// Returns `(repo_config, worktree_config, global_and_system_inputs)` in deterministic order.
    /// Absent paths are included so creating a previously missing config file invalidates cleanly.
    fn split_inputs(&self, repo: &GitRepoDirs) -> Option<(PathBuf, PathBuf, Vec<PathBuf>)> {
        let prefix = self.git.parent()?.parent()?;
        let repo_config = repo.common_git_dir.join("config");
        let worktree_config = self.dir.join("config.worktree");
        let mut globals = Vec::with_capacity(6);
        if let Some(data) = &self.program_data {
            globals.push(data.join("Git/config"));
        }
        if let Some(root) = prefix.parent() {
            globals.push(root.join("etc/gitconfig"));
        }
        globals.push(prefix.join("etc/gitconfig"));
        globals.push(self.xdg.join("git/config"));
        globals.push(self.home.join(".gitconfig"));
        globals.push(self.git.clone());
        Some((repo_config, worktree_config, globals))
    }
}

type Stamp = Option<(u64, u128)>;

#[derive(Clone)]
struct Input {
    path: PathBuf,
    wide: Vec<u16>,
    original: Stamp,
}

impl Input {
    fn capture(path: PathBuf) -> Option<Self> {
        let wide = crate::runner_win::to_wide_null(path.as_os_str());
        let original = Self::stamp(&path, &wide)?;
        Some(Self {
            path,
            wide,
            original,
        })
    }

    fn stamp(path: &Path, wide: &[u16]) -> Option<Stamp> {
        match crate::runner_win::try_stat_wide(wide, path) {
            Ok((size, Some(time), false)) => Some(Some((size, time))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(None),
            _ => None,
        }
    }

    fn unchanged(&self) -> bool {
        Self::stamp(&self.path, &self.wide) == Some(self.original)
    }

    fn to_stat_sig(&self) -> Option<(u64, Option<u128>)> {
        self.original.map(|(len, mt)| (len, Some(mt)))
    }
}

// -----------------------------------------------------------------------------
// Zero-race non-blocking Windows directory change tracker for permanent global/
// system config directories (never locks temp dirs or repo .git directories).
// -----------------------------------------------------------------------------

struct DirNotifyTracker {
    handle: usize,
    /// Even = idle/clean, odd = rearm in progress.
    gen: AtomicU64,
    rearm_lock: Mutex<()>,
}

impl Drop for DirNotifyTracker {
    fn drop(&mut self) {
        if self.handle != 0 {
            unsafe {
                FindCloseChangeNotification(self.handle as HANDLE);
            }
        }
    }
}

impl DirNotifyTracker {
    fn open(dir: &Path) -> Option<Arc<Self>> {
        let stripped = strip_verbatim_prefix(dir);
        let wide = crate::runner_win::to_wide_null(stripped.as_os_str());
        let filter = FILE_NOTIFY_CHANGE_FILE_NAME
            | FILE_NOTIFY_CHANGE_DIR_NAME
            | FILE_NOTIFY_CHANGE_SIZE
            | FILE_NOTIFY_CHANGE_LAST_WRITE;
        let handle = unsafe { FindFirstChangeNotificationW(wide.as_ptr(), 0, filter) };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return None;
        }
        Some(Arc::new(Self {
            handle: handle as usize,
            gen: AtomicU64::new(0),
            rearm_lock: Mutex::new(()),
        }))
    }

    /// Ensures the kernel change event is currently unsignaled and returns an even
    /// baseline generation strictly after any prior change notification was drained.
    fn snapshot_clean(&self) -> Option<u64> {
        let h = self.handle as HANDLE;
        if unsafe { WaitForSingleObject(h, 0) } == WAIT_TIMEOUT {
            let g = self.gen.load(Ordering::Acquire);
            if (g & 1) == 0
                && unsafe { WaitForSingleObject(h, 0) } == WAIT_TIMEOUT
                && self.gen.load(Ordering::Acquire) == g
            {
                return Some(g);
            }
        }
        let _guard = self.rearm_lock.lock();
        self.gen.fetch_add(1, Ordering::SeqCst); // odd
        let mut ok = true;
        for _ in 0..64 {
            match unsafe { WaitForSingleObject(h, 0) } {
                WAIT_TIMEOUT => break,
                WAIT_OBJECT_0 => {
                    if unsafe { FindNextChangeNotification(h) } == 0 {
                        ok = false;
                        break;
                    }
                }
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        let g = self.gen.fetch_add(1, Ordering::SeqCst) + 1; // even
        ok.then_some(g)
    }
}

fn temp_dir_lower() -> &'static str {
    static TEMP: OnceLock<String> = OnceLock::new();
    TEMP.get_or_init(|| normalize_win_path_lower(&std::env::temp_dir()))
}

fn normalize_win_path_lower(path: &Path) -> String {
    let s = strip_verbatim_prefix(path)
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    s.trim_end_matches('\\').to_owned()
}

fn is_under_temp_dir(path: &Path) -> bool {
    let temp = temp_dir_lower();
    if temp.is_empty() {
        return false;
    }
    let norm = normalize_win_path_lower(path);
    norm == temp
        || (norm.len() > temp.len()
            && norm.starts_with(temp)
            && norm.as_bytes()[temp.len()] == b'\\')
}

fn path_attrs(path: &Path) -> Option<u32> {
    let wide = crate::runner_win::to_wide_null(path.as_os_str());
    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    (attrs != INVALID_FILE_ATTRIBUTES).then_some(attrs)
}

/// Finds the deepest existing non-reparse directory ancestor of `target` (starting at
/// `target.parent()`). Returns `None` if any inspected component is a reparse point,
/// if `target` itself is a reparse point, or if no watchable ancestor exists.
fn watchable_ancestor(target: &Path) -> Option<PathBuf> {
    if is_under_temp_dir(target) {
        return None;
    }
    if let Some(attrs) = path_attrs(target) {
        if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return None;
        }
    }
    let mut cur = target.parent()?;
    loop {
        if is_under_temp_dir(cur) {
            return None;
        }
        if let Some(attrs) = path_attrs(cur) {
            if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                return None;
            }
            if (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                return Some(strip_verbatim_prefix(cur));
            }
            return None;
        }
        cur = cur.parent()?;
    }
}

fn acquire_dir_tracker(dir: &Path) -> Option<Arc<DirNotifyTracker>> {
    static TRACKERS: OnceLock<Mutex<HashMap<String, Arc<DirNotifyTracker>>>> = OnceLock::new();
    let map = TRACKERS.get_or_init(Default::default);
    let key = normalize_win_path_lower(dir);
    let mut guard = map.lock();
    if let Some(existing) = guard.get(&key) {
        return Some(existing.clone());
    }
    if guard.len() >= MAX_DIR_TRACKERS {
        return None;
    }
    let tracker = DirNotifyTracker::open(dir)?;
    guard.insert(key, tracker.clone());
    Some(tracker)
}

#[derive(Clone)]
struct GlobalWatches {
    /// Deduplicated `(tracker, baseline_gen)` pairs (at most 6 entries).
    watches: Vec<(Arc<DirNotifyTracker>, u64)>,
    /// Raw handles matching `watches` for a single `WaitForMultipleObjects(0)` call.
    handles: Vec<usize>,
}

impl GlobalWatches {
    fn capture(paths: &[PathBuf]) -> Option<Self> {
        let mut unique_keys: Vec<String> = Vec::with_capacity(paths.len());
        let mut trackers: Vec<Arc<DirNotifyTracker>> = Vec::with_capacity(paths.len());
        for path in paths {
            let anc = watchable_ancestor(path)?;
            let key = normalize_win_path_lower(&anc);
            if !unique_keys.iter().any(|k| k == &key) {
                let tracker = acquire_dir_tracker(&anc)?;
                unique_keys.push(key);
                trackers.push(tracker);
            }
        }
        let mut watches = Vec::with_capacity(trackers.len());
        let mut handles = Vec::with_capacity(trackers.len());
        for tracker in trackers {
            let snap = tracker.snapshot_clean()?;
            handles.push(tracker.handle);
            watches.push((tracker, snap));
        }
        Some(Self { watches, handles })
    }

    fn is_clean_fast(&self) -> bool {
        if self
            .watches
            .iter()
            .any(|(t, snap)| t.gen.load(Ordering::Acquire) != *snap)
        {
            return false;
        }
        if !self.handles.is_empty() {
            let res = unsafe {
                WaitForMultipleObjects(
                    self.handles.len() as u32,
                    self.handles.as_ptr() as *const HANDLE,
                    0,
                    0,
                )
            };
            if res != WAIT_TIMEOUT {
                return false;
            }
        }
        self.watches
            .iter()
            .all(|(t, snap)| t.gen.load(Ordering::Acquire) == *snap)
    }
}

// -----------------------------------------------------------------------------
// Strict, fail-closed in-process Git INI key scanner (matches git-config(1))
// -----------------------------------------------------------------------------

fn is_standard_windows_git_layout(git: &Path) -> bool {
    let Some(bin_dir) = git.parent().and_then(|p| p.file_name()) else {
        return false;
    };
    if !bin_dir.eq_ignore_ascii_case("bin") {
        return false;
    }
    let Some(prefix_name) = git
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
    else {
        return false;
    };
    matches!(
        prefix_name.to_ascii_lowercase().as_str(),
        "mingw64" | "mingw32" | "ucrt64" | "clangarm64" | "usr"
    )
}

/// Strictly parses key names from a single Git config file according to `git-config(1)`.
/// Returns `None` on ANY malformed syntax, unknown escape, or unclosed quote so the
/// caller falls back to authoritative `git config`.
fn parse_git_config_keys(raw: &[u8]) -> Option<Vec<String>> {
    let bytes = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(raw);
    let mut keys = Vec::new();
    let mut current_section: Option<String> = None;
    let mut i = 0usize;
    let n = bytes.len();

    while i < n {
        // Skip ASCII whitespace
        while i < n && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        }
        if i >= n {
            break;
        }
        // Comment line
        if matches!(bytes[i], b'#' | b';') {
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Section header: `[section]`, `[section "subsection"]`, or `[section.subsection]`
        if bytes[i] == b'[' {
            i += 1;
            let sec_start = i;
            while i < n && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
                i += 1;
            }
            if i == sec_start || i >= n {
                return None;
            }
            let section = std::str::from_utf8(&bytes[sec_start..i])
                .ok()?
                .to_ascii_lowercase();
            let full_prefix = if bytes[i] == b']' {
                i += 1;
                section
            } else if bytes[i] == b'.' {
                // Legacy `[section.subsection]` syntax (subsection is lowercased by Git)
                i += 1;
                let sub_start = i;
                while i < n && bytes[i] != b']' {
                    if matches!(bytes[i], b'\n' | b'\r' | b'"' | b'\\' | b' ' | b'\t') {
                        return None;
                    }
                    i += 1;
                }
                if i >= n || i == sub_start {
                    return None;
                }
                let sub = std::str::from_utf8(&bytes[sub_start..i])
                    .ok()?
                    .to_ascii_lowercase();
                i += 1; // consume ']'
                format!("{section}.{sub}")
            } else if matches!(bytes[i], b' ' | b'\t') {
                while i < n && matches!(bytes[i], b' ' | b'\t') {
                    i += 1;
                }
                if i >= n || bytes[i] != b'"' {
                    return None;
                }
                i += 1; // consume opening '"'
                let mut sub = Vec::new();
                let mut closed = false;
                while i < n {
                    match bytes[i] {
                        b'"' => {
                            i += 1;
                            closed = true;
                            break;
                        }
                        b'\\' => {
                            i += 1;
                            if i >= n {
                                return None;
                            }
                            match bytes[i] {
                                b'"' | b'\\' => {
                                    sub.push(bytes[i]);
                                    i += 1;
                                }
                                _ => return None,
                            }
                        }
                        b'\n' | b'\r' => return None,
                        b => {
                            sub.push(b);
                            i += 1;
                        }
                    }
                }
                if !closed || i >= n || bytes[i] != b']' {
                    return None;
                }
                i += 1; // consume ']'
                let sub_str = String::from_utf8(sub).ok()?.to_ascii_lowercase();
                format!("{section}.{sub_str}")
            } else {
                return None;
            };
            current_section = Some(full_prefix);
            continue;
        }

        // Variable entry: must be inside a section
        let prefix = current_section.as_ref()?;
        if !bytes[i].is_ascii_alphabetic() {
            return None;
        }
        let key_start = i;
        i += 1;
        while i < n && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
            i += 1;
        }
        let var = std::str::from_utf8(&bytes[key_start..i])
            .ok()?
            .to_ascii_lowercase();

        // Skip horizontal whitespace between variable name and `=` / EOL / comment
        while i < n && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i < n && bytes[i] == b'=' {
            i += 1;
            let mut in_quotes = false;
            while i < n {
                match bytes[i] {
                    b'"' => {
                        in_quotes = !in_quotes;
                        i += 1;
                    }
                    b'\\' => {
                        i += 1;
                        if i >= n {
                            return None;
                        }
                        match bytes[i] {
                            b'\n' => i += 1,
                            b'\r' => {
                                i += 1;
                                if i < n && bytes[i] == b'\n' {
                                    i += 1;
                                } else {
                                    return None;
                                }
                            }
                            b'"' | b'\\' | b'n' | b't' | b'b' => i += 1,
                            _ => return None,
                        }
                    }
                    b'\n' => {
                        if in_quotes {
                            return None;
                        }
                        i += 1;
                        break;
                    }
                    b'#' | b';' if !in_quotes => {
                        while i < n && bytes[i] != b'\n' {
                            i += 1;
                        }
                        break;
                    }
                    _ => i += 1,
                }
            }
            if in_quotes {
                return None;
            }
        } else if i < n {
            match bytes[i] {
                b'\n' | b'\r' => i += 1,
                b'#' | b';' => {
                    while i < n && bytes[i] != b'\n' {
                        i += 1;
                    }
                }
                _ => return None,
            }
        }

        keys.push(format!("{prefix}.{var}"));
    }

    Some(keys)
}

// -----------------------------------------------------------------------------
// Cached repo/environment configuration profile
// -----------------------------------------------------------------------------

struct Profile {
    generation: u64,
    git_raw: PathBuf,
    repo_config: Input,
    worktree_config: Input,
    watch_worktree_config: bool,
    global_inputs: Vec<Input>,
    global_watches: Option<GlobalWatches>,
    restrictions: Option<Restrictions>,
}

impl Profile {
    fn valid_by_stat(&self) -> bool {
        self.repo_config.unchanged()
            && self.worktree_config.unchanged()
            && self.global_inputs.iter().all(Input::unchanged)
    }

    /// Ultra-fast warm check:
    /// - When `global_watches` is active: 1 non-blocking `WaitForMultipleObjects(0)`
    ///   across all global/system config dirs + 1 `.git/config` stat (returned for
    ///   reuse by `BloodGitCache::capture_git_meta_stamp`) + optional `config.worktree`
    ///   stat only when `extensions.worktreeConfig` or `config.worktree` was active.
    /// - When `global_watches` is unavailable (e.g. temp dir fixtures, symlinks):
    ///   falls back to `valid_by_stat()`.
    fn check_fast_valid(&self) -> Option<Option<(u64, Option<u128>)>> {
        if !self.repo_config.unchanged() {
            return None;
        }
        if self.watch_worktree_config && !self.worktree_config.unchanged() {
            return None;
        }
        if let Some(gw) = &self.global_watches {
            if !gw.is_clean_fast() {
                return None;
            }
        } else {
            if !self.watch_worktree_config && !self.worktree_config.unchanged() {
                return None;
            }
            if !self.global_inputs.iter().all(Input::unchanged) {
                return None;
            }
        }
        Some(self.repo_config.to_stat_sig())
    }

    /// Attempts to refresh directory watch baselines after an unrelated file touched a
    /// watched global directory (e.g. `%USERPROFILE%`), preserving `generation` and
    /// `BloodGitCache` entries if every tracked config file stamp is unchanged.
    fn try_refresh_watches(&self) -> Option<Self> {
        let global_paths: Vec<PathBuf> =
            self.global_inputs.iter().map(|i| i.path.clone()).collect();
        let new_watches = GlobalWatches::capture(&global_paths);
        if !self.valid_by_stat() {
            return None;
        }
        if let Some(ref gw) = new_watches {
            if !gw.is_clean_fast() {
                return None;
            }
        }
        Some(Self {
            generation: self.generation,
            git_raw: self.git_raw.clone(),
            repo_config: self.repo_config.clone(),
            worktree_config: self.worktree_config.clone(),
            watch_worktree_config: self.watch_worktree_config,
            global_inputs: self.global_inputs.clone(),
            global_watches: new_watches,
            restrictions: self.restrictions,
        })
    }

    fn load(git_raw: &Path, ctx: &Context, repo: &GitRepoDirs) -> Option<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let (repo_cfg_path, wt_cfg_path, global_paths) = ctx.split_inputs(repo)?;

        // Arm global directory watches BEFORE capturing stamps and reading files so any
        // concurrent modification during load either fails the post-load check or signals
        // the very next `is_clean_fast()` call.
        let global_watches = GlobalWatches::capture(&global_paths);

        let repo_config = Input::capture(repo_cfg_path)?;
        let worktree_config = Input::capture(wt_cfg_path)?;
        let global_inputs = global_paths
            .into_iter()
            .map(Input::capture)
            .collect::<Option<Vec<_>>>()?;

        let (restrictions, watch_worktree_config) =
            match Self::read_native(ctx, repo, &repo_config, &worktree_config, &global_inputs) {
                Some((r, watch_wt)) => (Some(r), watch_wt),
                None => (
                    Self::read_via_git(ctx, repo, &repo_config, &worktree_config, &global_inputs),
                    true,
                ),
            };

        let mut profile = Self {
            generation: NEXT.fetch_add(1, Ordering::Relaxed),
            git_raw: git_raw.to_path_buf(),
            repo_config,
            worktree_config,
            watch_worktree_config,
            global_inputs,
            global_watches,
            restrictions,
        };
        if !profile.valid_by_stat() {
            return None;
        }
        if profile
            .global_watches
            .as_ref()
            .is_some_and(|gw| !gw.is_clean_fast())
        {
            let retry_paths: Vec<PathBuf> = profile
                .global_inputs
                .iter()
                .map(|i| i.path.clone())
                .collect();
            let fresh = GlobalWatches::capture(&retry_paths);
            if !profile.valid_by_stat() {
                return None;
            }
            profile.global_watches = fresh.filter(GlobalWatches::is_clean_fast);
        }
        Some(profile)
    }

    /// Strict fail-closed in-process Git config scanner. Returns `None` on ANY
    /// non-standard Git layout, active worktree config, large file, I/O error, or
    /// syntax ambiguity so `read_via_git` takes over authoritatively.
    fn read_native(
        ctx: &Context,
        _repo: &GitRepoDirs,
        repo_config: &Input,
        worktree_config: &Input,
        global_inputs: &[Input],
    ) -> Option<(Restrictions, bool)> {
        if !is_standard_windows_git_layout(&ctx.git) {
            return None;
        }
        let mut restrictions = Restrictions::default();
        let native_home = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from);
        if native_home
            .as_ref()
            .is_none_or(|p| !same_path(p, &ctx.home))
        {
            restrictions.paths = true;
        }

        // Scan global/system inputs (the final entry in `global_inputs` is `ctx.git`,
        // the second-to-last is `ctx.home/.gitconfig`) plus `repo_config`, avoiding
        // repeated `std::fs::canonicalize` calls on distinct non-matching paths.
        let global_cfg_len = global_inputs.len().saturating_sub(1);
        let home_cfg_idx = global_cfg_len.saturating_sub(1);
        let mut seen: Vec<String> = Vec::with_capacity(global_cfg_len + 1);
        let mut saw_worktree_config_ext = false;

        let mut scan_one = |input: &Input, native_source: bool| -> Option<()> {
            let Some((size, _)) = input.original else {
                return Some(());
            };
            if size > MAX_NATIVE_CONFIG_BYTES {
                return None;
            }
            let norm = normalize_win_path_lower(&input.path);
            if seen.iter().any(|p| p == &norm) {
                return Some(());
            }
            seen.push(norm);

            let bytes = std::fs::read(&input.path).ok()?;
            if bytes.len() as u64 > MAX_NATIVE_CONFIG_BYTES {
                return None;
            }
            let keys = parse_git_config_keys(&bytes)?;
            for key in &keys {
                if key == "extensions.worktreeconfig" {
                    saw_worktree_config_ext = true;
                }
                restrictions.observe(key, native_source);
            }
            Some(())
        };

        for (idx, input) in global_inputs[..global_cfg_len].iter().enumerate() {
            scan_one(input, idx == home_cfg_idx)?;
        }
        scan_one(repo_config, true)?;

        // If `extensions.worktreeConfig` is declared AND `config.worktree` exists on disk,
        // defer to authoritative `git config` so Git determines whether worktree overrides apply.
        if saw_worktree_config_ext && worktree_config.original.is_some() {
            return None;
        }

        let watch_worktree_config = saw_worktree_config_ext || worktree_config.original.is_some();
        Some((restrictions, watch_worktree_config))
    }

    /// Authoritative `git config` fallback. Failures are cached as `restrictions: None`
    /// with the same file stamps so a broken config does not spawn Git repeatedly.
    fn read_via_git(
        ctx: &Context,
        repo: &GitRepoDirs,
        repo_config: &Input,
        worktree_config: &Input,
        global_inputs: &[Input],
    ) -> Option<Restrictions> {
        let root = strip_verbatim_prefix(&repo.worktree_root);
        let mut command = Command::new(&ctx.git);
        for (name, path) in [
            ("USERPROFILE", &ctx.user_profile),
            ("ProgramData", &ctx.program_data),
        ] {
            if let Some(p) = path {
                command.env(name, p);
            } else {
                command.env_remove(name);
            }
        }
        let out = command
            .current_dir(&root)
            .args([
                "config",
                "--null",
                "--list",
                "--name-only",
                "--show-origin",
                "--no-includes",
            ])
            .env("HOME", &ctx.home)
            .env("XDG_CONFIG_HOME", &ctx.xdg)
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_GLOBAL")
            .env_remove("GIT_CONFIG_SYSTEM")
            .env_remove("GIT_CONFIG_NOSYSTEM")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(DETACHED_PROCESS)
            .output()
            .ok()?;
        if !out.status.success() || out.stdout.len() > 4 * 1024 * 1024 {
            return None;
        }
        let mut restrictions = Restrictions::default();
        // Blood reads the process profile. Alternate homes must not borrow its defaults.
        let native_home = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from);
        if native_home
            .as_ref()
            .is_none_or(|p| !same_path(p, &ctx.home))
        {
            restrictions.paths = true;
        }
        if out.stdout.is_empty() {
            return Some(restrictions);
        }
        let mut pairs = out.stdout.strip_suffix(&[0])?.split(|b| *b == 0);
        let mut last = None;
        let mut native_source = false;
        while let Some(origin) = pairs.next() {
            let key = std::str::from_utf8(pairs.next()?).ok()?;
            if last != Some(origin) {
                let path = root.join(std::str::from_utf8(origin.strip_prefix(b"file:")?).ok()?);
                let tracked = std::iter::once(repo_config)
                    .chain(std::iter::once(worktree_config))
                    .chain(global_inputs.iter())
                    .any(|input| input.original.is_some() && same_path(&input.path, &path));
                if !tracked {
                    return None;
                }
                if same_path(&ctx.dir.join("config.worktree"), &path) {
                    return Some(Restrictions::all());
                }
                native_source = same_path(&repo.common_git_dir.join("config"), &path)
                    || same_path(&ctx.home.join(".gitconfig"), &path);
                last = Some(origin);
            }
            restrictions.observe(&key.to_ascii_lowercase(), native_source);
        }
        Some(restrictions)
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    if normalize_win_path_lower(a) == normalize_win_path_lower(b) {
        return true;
    }
    matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
}

fn fast_default_cache() -> &'static RwLock<HashMap<PathBuf, Arc<Profile>>> {
    static FAST_CACHE: OnceLock<RwLock<HashMap<PathBuf, Arc<Profile>>>> = OnceLock::new();
    FAST_CACHE.get_or_init(Default::default)
}

fn publish_fast_default(git_dir: &Path, profile: &Arc<Profile>) {
    let mut map = fast_default_cache().write();
    if map.len() >= 64 && !map.contains_key(git_dir) {
        map.clear();
    }
    map.insert(git_dir.to_path_buf(), profile.clone());
}

fn profile(
    git: &Path,
    repo: &mut GitRepoDirs,
    env: &HashMap<OsString, OsString>,
    load: bool,
) -> Option<Arc<Profile>> {
    let is_default_env = EnvPaths::matches_default(env);

    // Ultra-fast zero-allocation read path for the process-default environment.
    if is_default_env {
        if let Some(p) = fast_default_cache()
            .read()
            .get(repo.git_dir.as_path())
            .cloned()
        {
            if p.git_raw == git {
                if let Some(cfg_sig) = p.check_fast_valid() {
                    repo.config_sig = Some(cfg_sig);
                    return Some(p);
                }
            }
        }
    }

    // Concurrent cold calls share one probe per context. Inline callers never wait
    // behind an in-flight probe or start a child themselves.
    type Slot = Arc<Mutex<Option<Arc<Profile>>>>;
    static CACHE: OnceLock<RwLock<HashMap<Context, Slot>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let ctx = Context::new(git, repo, env)?;
    let existing = cache.read().get(&ctx).cloned();
    let slot = match existing {
        Some(slot) => slot,
        None if !load => return None,
        None => {
            let mut map = cache.write();
            if map.len() >= 64 && !map.contains_key(&ctx) {
                map.retain(|_, entry| Arc::strong_count(entry) > 1);
                if map.len() >= 64 {
                    return None;
                }
            }
            map.entry(ctx.clone()).or_default().clone()
        }
    };
    let mut guard = if load { slot.lock() } else { slot.try_lock()? };
    if let Some(p) = guard.as_ref() {
        if let Some(cfg_sig) = p.check_fast_valid() {
            repo.config_sig = Some(cfg_sig);
            return Some(p.clone());
        }
        // If a watched global directory saw an unrelated write, refresh the watch baseline
        // in place without bumping `generation` or evicting cached Git results.
        if load && p.global_watches.is_some() {
            if let Some(refreshed) = p.try_refresh_watches() {
                let p_arc = Arc::new(refreshed);
                repo.config_sig = Some(p_arc.repo_config.to_stat_sig());
                *guard = Some(p_arc.clone());
                if is_default_env {
                    publish_fast_default(&repo.git_dir, &p_arc);
                }
                return Some(p_arc);
            }
        }
    }
    if !load {
        return None;
    }
    let p = Arc::new(Profile::load(git, &ctx, repo)?);
    repo.config_sig = Some(p.repo_config.to_stat_sig());
    *guard = Some(p.clone());
    if is_default_env {
        publish_fast_default(&repo.git_dir, &p);
    }
    Some(p)
}

/// A miss in the inline dispatcher must defer to the blocking worker.
pub(super) fn admit(
    git: &Path,
    repo: &mut GitRepoDirs,
    env: &HashMap<OsString, OsString>,
    q: &ReadOnlyGitQuery,
    load: bool,
) -> Option<()> {
    let p = profile(git, repo, env, load)?;
    if p.restrictions?.blocks(q) {
        return None;
    }
    repo.config_generation = p.generation;
    Some(())
}

pub(crate) fn configuration_policy(
    cwd: &Path,
    env: &HashMap<OsString, OsString>,
) -> Option<serde_json::Value> {
    let mut repo = discover_git_repo(cwd)?;
    let git = cached_path_git_exe(cwd, env)?;
    let env_decision = evaluate_git_acceleration(env, None);
    let policy = if matches!(env_decision, GitAccelDecision::Bypass(ref reason) if !reason.is_partial_scope())
    {
        None
    } else {
        profile(&git, &mut repo, env, true).and_then(|p| p.restrictions)
    };
    let mut result = serde_json::Map::new();
    for (name, args) in [
        ("branch", &["branch", "--show-current"][..]),
        ("ls_files", &["ls-files"]),
        ("status", &["status", "--porcelain"]),
        ("diff", &["diff", "--stat"]),
        ("log", &["log", "-1", "--oneline"]),
        ("short_head", &["rev-parse", "--short", "HEAD"]),
    ] {
        let argv = args.iter().map(OsString::from).collect::<Vec<_>>();
        let (_, query) = parse_poolable_git_query(&argv, cwd)?;
        let decision = match evaluate_git_acceleration(env, Some(&query)) {
            GitAccelDecision::Bypass(_) => "environment",
            _ => match &policy {
                None => "unverified",
                Some(p) if p.blocks(&query) => "file_override",
                Some(_) => "eligible",
            },
        };
        result.insert(name.to_owned(), decision.into());
    }
    Some(result.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn scope_is_operation_specific() {
        let mut limits = Restrictions::default();
        limits.observe("diff.renames", false);
        assert!(limits.blocks(&ReadOnlyGitQuery::Status { flags: 0 }));
        assert!(!limits.blocks(&ReadOnlyGitQuery::LsFiles { nul_sep: false }));
        limits.observe("core.abbrev", false);
        assert!(limits.blocks(&ReadOnlyGitQuery::RevParse {
            rev: "HEAD".into(),
            short: Some(None)
        }));
        assert!(!limits.blocks(&ReadOnlyGitQuery::RevParse {
            rev: "HEAD".into(),
            short: Some(Some(9))
        }));
        limits.observe("includeif.onbranch:main.path", false);
        assert!(limits.blocks(&ReadOnlyGitQuery::LsFiles { nul_sep: true }));
        assert!(limits.blocks(&ReadOnlyGitQuery::BranchShowCurrent));
    }

    #[test]
    fn native_config_scanner_matches_git_config_key_for_key() {
        let env = crate::runner_win::cached_process_env();
        let Some(git) = cached_path_git_exe(Path::new("."), &env) else {
            return;
        };
        let dir = std::env::temp_dir().join(format!(
            "fastsh_cfg_parse_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        let cfg = dir.join("sample.gitconfig");
        let content = concat!(
            "\u{FEFF}# Leading comment with BOM\n",
            "; Semicolon comment\n",
            "[core]\n",
            "\tautocrlf = true # trailing comment\n",
            "\tquotepath = false\n",
            "\tbare\n",
            "\teditor = \"code --wait \\\"path\\\"\\\\x\"\n",
            "\tmultiline = hello \\\n",
            "\t\tworld\n",
            "[diff \"astextplain\"]\n",
            "\ttextconv = astextplain\n",
            "[credential \"https://dev.azure.com\"] useHttpPath = true\n",
            "[branch.main]\n",
            "\tremote = origin\n",
            "[includeIf \"onbranch:main\"]\n",
            "\tpath = extra.inc\n",
        );
        fs::write(&cfg, content.as_bytes()).unwrap();

        let parsed = parse_git_config_keys(content.as_bytes()).expect("valid git config");
        let out = Command::new(&git)
            .args(["config", "--null", "--list", "--name-only", "--no-includes", "--file"])
            .arg(&cfg)
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .creation_flags(DETACHED_PROCESS)
            .output()
            .unwrap();
        assert!(out.status.success());
        let expected: Vec<String> = out
            .stdout
            .strip_suffix(&[0])
            .unwrap()
            .split(|b| *b == 0)
            .map(|b| std::str::from_utf8(b).unwrap().to_ascii_lowercase())
            .collect();
        assert_eq!(parsed, expected);

        // Malformed inputs must fail closed (return None so git config takes over)
        assert!(parse_git_config_keys(b"[malformed\n").is_none());
        assert!(parse_git_config_keys(b"orphan = 1\n").is_none());
        assert!(parse_git_config_keys(b"[core]\nkey = \"unclosed\n").is_none());
        assert!(parse_git_config_keys(b"[core]\nkey = bad\\z\n").is_none());
        assert!(parse_git_config_keys(b"[core \"unclosed]\nkey = 1\n").is_none());

        // Compare full native Restrictions vs read_via_git on a real temp repo
        assert!(Command::new(&git)
            .current_dir(&dir)
            .args(["init", "-q"])
            .creation_flags(DETACHED_PROCESS)
            .status()
            .unwrap()
            .success());
        let repo = discover_git_repo(&dir).unwrap();
        let ctx = Context::new(&git, &repo, &env).unwrap();
        let (rc, wc, gs) = ctx.split_inputs(&repo).unwrap();
        let rc_in = Input::capture(rc).unwrap();
        let wc_in = Input::capture(wc).unwrap();
        let gs_in: Vec<Input> = gs.into_iter().map(Input::capture).collect::<Option<_>>().unwrap();
        let (native_r, _) = Profile::read_native(&ctx, &repo, &rc_in, &wc_in, &gs_in).unwrap();
        let git_r = Profile::read_via_git(&ctx, &repo, &rc_in, &wc_in, &gs_in).unwrap();
        assert_eq!(native_r, git_r);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dir_notify_tracker_detects_zero_delay_writes() {
        let dir = std::env::temp_dir().join(format!(
            "fastsh_notify_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        let file = dir.join("cfg");
        {
            let tracker = DirNotifyTracker::open(&dir).expect("open dir notify");
            let mut snap = tracker.snapshot_clean().unwrap();
            let handles = [tracker.handle];
            for iter in 0..50u32 {
                // Before write: unsignaled
                assert_eq!(
                    unsafe { WaitForMultipleObjects(1, handles.as_ptr() as *const HANDLE, 0, 0) },
                    WAIT_TIMEOUT
                );
                // Write and IMMEDIATELY check with 0 ns delay
                fs::write(&file, format!("iter={iter}\n")).unwrap();
                assert_eq!(
                    unsafe { WaitForMultipleObjects(1, handles.as_ptr() as *const HANDLE, 0, 0) },
                    WAIT_OBJECT_0,
                    "zero-delay NTFS notification missed write on iter {iter}"
                );
                let next_snap = tracker.snapshot_clean().unwrap();
                assert!(next_snap > snap && (next_snap & 1) == 0);
                snap = next_snap;
            }
            // Drop tracker BEFORE remove_dir_all so handle closes cleanly
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cold_inline_miss_then_invalidation_and_recovery() {
        let mut env = crate::runner_win::cached_process_env();
        let Some(git) = cached_path_git_exe(Path::new("."), &env) else {
            return;
        };
        let dir = std::env::temp_dir().join(format!(
            "fastsh_profile_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        env.insert("XDG_CONFIG_HOME".into(), dir.join("xdg").into_os_string());
        assert!(Command::new(&git)
            .current_dir(&dir)
            .args(["init", "-q"])
            .creation_flags(DETACHED_PROCESS)
            .status()
            .unwrap()
            .success());
        let mut repo = discover_git_repo(&dir).unwrap();
        let status = ReadOnlyGitQuery::Status { flags: 0 };
        assert!(admit(&git, &mut repo, &env, &status, false).is_none());
        let git_ref = &git;
        let env_ref = &env;
        std::thread::scope(|scope| {
            let probes: Vec<_> = (0..4)
                .map(|_| {
                    let mut r = repo.clone();
                    scope.spawn(move || profile(git_ref, &mut r, env_ref, true).unwrap().generation)
                })
                .collect();
            let versions: Vec<_> = probes.into_iter().map(|p| p.join().unwrap()).collect();
            assert!(versions.iter().all(|g| *g == versions[0]));
        });
        admit(&git, &mut repo, &env, &status, true).unwrap();
        let generation = repo.config_generation;
        admit(&git, &mut repo, &env, &status, false).unwrap();
        assert_eq!(generation, repo.config_generation);
        let global = dir.join("xdg/git/config");
        fs::create_dir_all(global.parent().unwrap()).unwrap();
        fs::write(&global, b"[status]\nshowUntrackedFiles = no\n").unwrap();
        assert!(admit(&git, &mut repo, &env, &status, false).is_none());
        assert!(admit(&git, &mut repo, &env, &status, true).is_none());
        admit(
            &git,
            &mut repo,
            &env,
            &ReadOnlyGitQuery::LsFiles { nul_sep: false },
            false,
        )
        .unwrap();
        assert_ne!(generation, repo.config_generation);
        fs::write(&global, b"[include]\npath = absent\n").unwrap();
        assert!(admit(&git, &mut repo, &env, &status, true).is_none());
        fs::write(&global, b"[malformed\n").unwrap();
        assert!(admit(&git, &mut repo, &env, &status, true).is_none());
        let negative = profile(&git, &mut repo, &env, false).unwrap();
        assert!(negative.restrictions.is_none());
        assert_eq!(
            negative.generation,
            profile(&git, &mut repo, &env, true).unwrap().generation
        );
        fs::remove_file(global).unwrap();
        admit(&git, &mut repo, &env, &status, true).unwrap();
        assert_ne!(generation, repo.config_generation);
        fs::create_dir_all(dir.join("xdg/git")).unwrap();
        fs::write(dir.join("xdg/git/config"), b"[log]\ndecorate = always\n").unwrap();
        let log = ReadOnlyGitQuery::LogOneline {
            rev: "HEAD".into(),
            limit: 1,
            first_parent: false,
        };
        assert!(admit(&git, &mut repo, &env, &log, true).is_none());
        admit(&git, &mut repo, &env, &status, false).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }
}
