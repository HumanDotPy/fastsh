//! Operation-specific policy for configuration read from disk. Git parses the
//! files; we retain only capability flags and file identities, never config values.
//! Per-command -c and environment overrides are still checked on every request.
use super::*;
use std::sync::atomic::AtomicU64;

#[derive(Default, Clone, Copy, Debug)]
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
        let get = |name: &str| {
            lookup_env_unique_ci(env, name)
                .ok()
                .map(|v| v.map(PathBuf::from))
        };
        let user_profile = get("USERPROFILE")?;
        let home = get("HOME")?.or_else(|| user_profile.clone())?;
        let xdg = get("XDG_CONFIG_HOME")?.unwrap_or_else(|| home.join(".config"));
        let program_data = get("ProgramData")?;
        if !home.is_absolute() || !xdg.is_absolute() {
            return None;
        }
        Some(Self {
            git: strip_verbatim_prefix(git),
            dir: repo.git_dir.clone(),
            home,
            xdg,
            program_data,
            user_profile,
        })
    }

    fn inputs(&self, repo: &GitRepoDirs) -> Option<Vec<PathBuf>> {
        // Include absent paths so creating a config file invalidates the profile too.
        let prefix = self.git.parent()?.parent()?;
        let mut files = vec![
            repo.common_git_dir.join("config"),
            self.dir.join("config.worktree"),
            self.home.join(".gitconfig"),
            self.xdg.join("git/config"),
            prefix.join("etc/gitconfig"),
            self.git.clone(),
        ];
        if let Some(root) = prefix.parent() {
            files.push(root.join("etc/gitconfig"));
        }
        if let Some(data) = &self.program_data {
            files.push(data.join("Git/config"));
        }
        Some(files)
    }
}

type Stamp = Option<(u64, u128)>;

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
}
struct Profile {
    generation: u64,
    files: Vec<Input>,
    restrictions: Option<Restrictions>,
}

impl Profile {
    fn valid(&self) -> bool {
        self.files
            .iter()
            .all(|file| Input::stamp(&file.path, &file.wide) == Some(file.original))
    }

    fn load(ctx: &Context, repo: &GitRepoDirs) -> Option<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let files = ctx
            .inputs(repo)?
            .into_iter()
            .map(Input::capture)
            .collect::<Option<Vec<_>>>()?;
        let restrictions = Self::read(ctx, repo, &files);
        let profile = Self {
            generation: NEXT.fetch_add(1, Ordering::Relaxed),
            files,
            restrictions,
        };
        profile.valid().then_some(profile)
    }

    // Cache failures as unverified with the same dependency checks. This avoids
    // running a second Git process on every request while a config is broken.
    fn read(ctx: &Context, repo: &GitRepoDirs, files: &[Input]) -> Option<Restrictions> {
        let root = strip_verbatim_prefix(&repo.worktree_root);
        // Never request values. An include may depend on branch, remotes or a
        // missing file. Leave these repositories to Git rather than caching a
        // partial view of their include graph.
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
                if !files
                    .iter()
                    .any(|input| input.original.is_some() && same_path(&input.path, &path))
                {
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
    strip_verbatim_prefix(a) == strip_verbatim_prefix(b)
        || matches!((std::fs::canonicalize(a),std::fs::canonicalize(b)),(Ok(x),Ok(y)) if x==y)
}

fn profile(
    git: &Path,
    repo: &GitRepoDirs,
    env: &HashMap<OsString, OsString>,
    load: bool,
) -> Option<Arc<Profile>> {
    // Concurrent cold calls share one Git process per context. Inline callers
    // never wait behind an in-flight probe or start a child themselves.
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
    if let Some(p) = guard.as_ref().filter(|p| p.valid()) {
        return Some(p.clone());
    }
    if !load {
        return None;
    }
    let p = Arc::new(Profile::load(&ctx, repo)?);
    *guard = Some(p.clone());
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
    let repo = discover_git_repo(cwd)?;
    let git = cached_path_git_exe(cwd, env)?;
    let env_decision = evaluate_git_acceleration(env, None);
    let policy = if matches!(env_decision, GitAccelDecision::Bypass(ref reason) if !reason.is_partial_scope())
    {
        None
    } else {
        profile(&git, &repo, env, true).and_then(|p| p.restrictions)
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
        std::thread::scope(|scope| {
            let probes: Vec<_> = (0..4)
                .map(|_| scope.spawn(|| profile(&git, &repo, &env, true).unwrap().generation))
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
        let negative = profile(&git, &repo, &env, false).unwrap();
        assert!(negative.restrictions.is_none());
        assert_eq!(
            negative.generation,
            profile(&git, &repo, &env, true).unwrap().generation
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
