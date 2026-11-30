//! Per-project tool environment.
//!
//! `hookah` hooks are installed once for all projects, but the tools of one project may need
//! their own environment: a JDK, a Maven `settings.xml` for a corporate registry, a `PATH`
//! entry. [`resolve`] works out the variables for a directory and [`ProjectEnvRunner`] applies
//! them to every tool process spawned for it, in every phase (the baseline job included).
//!
//! Sources, lowest to highest precedence:
//!
//! 1. `<root>/.hookah.toml`, `[env]`: committed, shared with the team;
//! 2. `<root>/.hookah.local.toml`, `[env]`: personal, not committed;
//! 3. the user config, every `[[project]]` whose `path` matches the root, in file order (later
//!    sections win): the place for repositories that cannot take a file.
//!
//! The root is the nearest directory, from the tool's working directory up to the git root,
//! that holds a `.hookah.toml` or `.hookah.local.toml`; failing that the git root; failing that
//! the working directory itself. A broken file is skipped with a warning and never blocks.

mod expand;
pub(crate) mod file;
mod runner;

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Instant;

use hookah_domain::model::ModelFilter;

pub use runner::ProjectEnvRunner;

use expand::{
    CompiledPattern, Context, expand, matches, matches_against_segs, may_match_tree, normalize_cow,
};

/// Project config file shared with the team.
pub const PROJECT_FILE: &str = ".hookah.toml";
/// Personal project config file, kept out of version control.
pub const LOCAL_FILE: &str = ".hookah.local.toml";
/// Environment variable that names the user config file.
pub const CONFIG_VAR: &str = "HOOKAH_CONFIG";
/// Environment variable that overrides the configured model filter (comma-separated patterns).
pub const MODELS_VAR: &str = "HOOKAH_MODELS";

/// An environment lookup.
pub type VarFn = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// The machine facts config resolution depends on, injectable for tests.
pub struct Host {
    /// Environment lookup.
    pub var: VarFn,
    /// Whether the host is Windows (path matching ignores case there).
    pub windows: bool,
}

impl Host {
    /// The running process's environment.
    pub fn from_process() -> Self {
        Self {
            var: Box::new(|name| std::env::var(name).ok()),
            windows: cfg!(windows),
        }
    }

    fn home(&self) -> Option<String> {
        let name = if self.windows { "USERPROFILE" } else { "HOME" };
        (self.var)(name).filter(|h| !h.is_empty())
    }

    /// The user config path: `$HOOKAH_CONFIG` when absolute; on Windows
    /// `%APPDATA%\hookah\config.toml`; elsewhere `$XDG_CONFIG_HOME/hookah/config.toml` when that is
    /// absolute, else `~/.config/hookah/config.toml` (macOS included).
    pub fn user_config(&self) -> Option<PathBuf> {
        let absolute = |name: &str| {
            (self.var)(name)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        };
        if let Some(path) = absolute(CONFIG_VAR) {
            return Some(path);
        }
        let base = if self.windows {
            absolute("APPDATA").or_else(|| {
                self.home()
                    .map(|h| PathBuf::from(h).join("AppData").join("Roaming"))
            })
        } else {
            absolute("XDG_CONFIG_HOME")
                .or_else(|| self.home().map(|h| PathBuf::from(h).join(".config")))
        };
        base.map(|b| b.join("hookah").join("config.toml"))
    }
}

/// One variable of the effective environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvEntry {
    /// Variable name.
    pub key: String,
    /// Expanded value.
    pub value: String,
    /// The file (and for the user config, the section) that set it last.
    pub source: String,
}

/// The effective model filter and where it came from.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModelSetting {
    /// Which models hooks run for.
    pub filter: ModelFilter,
    /// The config file, `[[project]]` section, or environment variable that set it.
    pub source: Option<String>,
}

/// What config says about one project.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProjectEnv {
    /// The config root.
    pub root: PathBuf,
    /// The git checkout root, or [`ProjectEnv::root`] when there is none.
    pub git_root: PathBuf,
    /// The user config path, if one can be resolved (it may not exist).
    pub user_config: Option<PathBuf>,
    /// Config files that exist and parsed, lowest precedence first.
    pub files: Vec<PathBuf>,
    /// The effective variables, sorted by name.
    pub entries: Vec<EnvEntry>,
    /// The effective model filter for hook invocations.
    pub models: ModelSetting,
    /// Problems that made a file or value be skipped.
    pub warnings: Vec<String>,
}

impl ProjectEnv {
    /// The variables as `(name, value)` pairs.
    pub fn pairs(&self) -> Vec<(String, String)> {
        self.entries
            .iter()
            .map(|e| (e.key.clone(), e.value.clone()))
            .collect()
    }
}

/// Resolves the environment for tools that run in `dir`.
pub fn resolve(dir: &Path, host: &Host) -> ProjectEnv {
    let dir = dunce::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let (root, git_root) = roots(&dir);
    let home = host.home();
    let (root_text, git_text) = (text(&root), text(&git_root));
    let ctx = Context {
        home: home.as_deref(),
        root: &root_text,
        git_root: &git_text,
        var: &*host.var,
    };
    let mut out = ProjectEnv {
        root: root.clone(),
        git_root: git_root.clone(),
        user_config: host.user_config(),
        ..ProjectEnv::default()
    };
    let mut layers: Vec<(String, BTreeMap<String, String>)> = Vec::new();
    let mut user_models: Option<ModelSetting> = None;
    let mut models: Option<ModelSetting> = None;
    for name in [PROJECT_FILE, LOCAL_FILE] {
        let path = root.join(name);
        if let Some(parsed) = load(&path, &mut out) {
            let source = text(&path);
            if let Some(list) = parsed.models {
                models = Some(ModelSetting {
                    filter: ModelFilter::from_patterns(list),
                    source: Some(source.clone()),
                });
            }
            layers.push((source, parsed.env));
        }
    }
    if let Some(user) = out.user_config.clone()
        && let Some(parsed) = load(&user, &mut out)
    {
        if let Some(list) = parsed.models {
            user_models = Some(ModelSetting {
                filter: ModelFilter::from_patterns(list),
                source: Some(text(&user)),
            });
        }
        for section in parsed.project {
            let pattern = expand(&section.path, &ctx);
            if matches(&pattern, &root_text, host.windows) {
                let source = format!("{} [[project]] path = {:?}", text(&user), section.path);
                if let Some(list) = section.models {
                    models = Some(ModelSetting {
                        filter: ModelFilter::from_patterns(list),
                        source: Some(source.clone()),
                    });
                }
                layers.push((source, section.env));
            }
        }
    }
    out.models = models.or(user_models).unwrap_or_default();
    if let Some(raw) = (host.var)(MODELS_VAR) {
        let parts: Vec<String> = raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        if !parts.is_empty() {
            out.models = ModelSetting {
                filter: ModelFilter::from_patterns(parts),
                source: Some(MODELS_VAR.to_owned()),
            };
        }
    }
    let mut merged: BTreeMap<String, EnvEntry> = BTreeMap::new();
    for (source, env) in layers {
        for (key, value) in env {
            let value = expand(&value, &ctx);
            let entry = EnvEntry {
                key: key.clone(),
                value,
                source: source.clone(),
            };
            merged.insert(key, entry);
        }
    }
    out.entries = merged.into_values().collect();
    out
}

/// True if global configuration (`HOOKAH_MODELS` or the user config file) currently defines any
/// model restriction, without needing a workspace directory.
///
/// Used when a model-switch event omits `cwd` so a fresh session still caches the switched model
/// when global filtering is active, while leaving default unfiltered installations untouched.
pub fn has_global_model_filter(host: &Host) -> bool {
    if let Some(raw) = (host.var)(MODELS_VAR) {
        let parts: Vec<String> = raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        if !parts.is_empty() {
            return !ModelFilter::from_patterns(parts).is_all();
        }
    }
    let Some(user_path) = host.user_config() else {
        return false;
    };
    let Ok(content) = std::fs::read_to_string(user_path) else {
        return false;
    };
    let Ok(parsed) = file::parse(&content) else {
        return false;
    };
    let top_restricted = parsed
        .models
        .as_ref()
        .is_some_and(|list| !ModelFilter::from_patterns(list.iter().cloned()).is_all());
    let any_section_restricted = parsed.project.iter().any(|section| {
        section
            .models
            .as_ref()
            .is_some_and(|list| !ModelFilter::from_patterns(list.iter().cloned()).is_all())
    });
    top_restricted || any_section_restricted
}

/// Outcome of scanning one or more workspace trees for an effective model restriction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeFilterScan {
    /// Found an effective model restriction.
    Found,
    /// Completed scanning every workspace tree and found no effective model restriction.
    None,
    /// Stopped early because the caller's deadline expired before scanning finished.
    TimedOut,
}

/// True if `dir` itself, a matching `[[project]]` section of the user config, `HOOKAH_MODELS`, or
/// any nested `.hookah.toml` / `.hookah.local.toml` below `dir` currently restricts models (i.e.
/// resolves to something other than [`ModelFilter::All`]).
///
/// When `HOOKAH_MODELS` is set in the environment it overrides every config file, so
/// `HOOKAH_MODELS="*"` immediately returns `false` without walking the tree.
pub fn has_model_filter_in_tree(dir: &Path, host: &Host) -> bool {
    matches!(
        has_model_filter_in_trees_until(std::slice::from_ref(&dir.to_path_buf()), host, None),
        TreeFilterScan::Found
    )
}

/// Scans all `roots` for an effective model restriction, checking every root directly first and
/// then walking nested directories round-robin in breadth-first order so a large unrestricted
/// workspace cannot starve a smaller filtered workspace.
///
/// Stops early and returns [`TreeFilterScan::TimedOut`] once `deadline` passes (if set),
/// distinguishing an incomplete scan from a completed [`TreeFilterScan::None`] result.
pub fn has_model_filter_in_trees_until(
    roots: &[PathBuf],
    host: &Host,
    deadline: Option<Instant>,
) -> TreeFilterScan {
    if let Some(raw) = (host.var)(MODELS_VAR) {
        let parts: Vec<String> = raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        if !parts.is_empty() {
            return if ModelFilter::from_patterns(parts).is_all() {
                TreeFilterScan::None
            } else {
                TreeFilterScan::Found
            };
        }
    }
    if roots.is_empty() {
        return TreeFilterScan::None;
    }
    let user_config = host.user_config();
    let user_text = user_config.as_deref().map(text);
    let user_parsed = user_config
        .as_deref()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|content| file::parse(&content).ok());
    let home = host.home();
    let mut queues = Vec::with_capacity(roots.len());
    let mut unpruned_list = Vec::with_capacity(roots.len());
    for (root_idx, root) in roots.iter().enumerate() {
        let dir = dunce::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let resolved = resolve(&dir, host);
        if !resolved.models.filter.is_all() {
            return TreeFilterScan::Found;
        }
        let mut check_unmarked = false;
        let mut unpruned = Unpruned::default();
        if let Some(parsed) = &user_parsed {
            let dir_text = text(&dir);
            let (root_text, git_text) = (text(&resolved.root), text(&resolved.git_root));
            let ctx = Context {
                home: home.as_deref(),
                root: &root_text,
                git_root: &git_text,
                var: &*host.var,
            };
            let any_dynamic = parsed
                .project
                .iter()
                .any(|s| s.path.contains("{root}") || s.path.contains("{git_root}"));
            for section in &parsed.project {
                let restricted = section
                    .models
                    .as_ref()
                    .is_some_and(|list| !ModelFilter::from_patterns(list.iter().cloned()).is_all());
                if !restricted {
                    continue;
                }
                if let Some(user_text) = &user_text {
                    unpruned
                        .rule_sources
                        .push(format!("{user_text} [[project]] path = {:?}", section.path));
                }
                if section.path.contains("{root}") || section.path.contains("{git_root}") {
                    unpruned.has_dynamic = true;
                    unpruned.dynamic_patterns.push(section.path.clone());
                    continue;
                }
                let expanded = expand(&section.path, &ctx);
                // Ignore static sections that cannot match `dir` or any descendant of `dir`, and
                // static sections that already matched `resolved.root` (since `resolved` stayed
                // `All`, a later static section matching `resolved.root` overrode them for the
                // whole subtree).
                if !may_match_tree(&expanded, &dir_text, host.windows) {
                    continue;
                }
                let already_overridden_at_root =
                    !any_dynamic && matches(&expanded, &root_text, host.windows);
                if !already_overridden_at_root {
                    unpruned
                        .static_patterns
                        .push(CompiledPattern::new(&expanded, host.windows));
                }
            }
            // Without an enclosing config or Git root, unmarked directories can match user project
            // rules under their own paths—but only when at least one relevant static or dynamic
            // rule can actually match inside `dir`. Once a root is established, only a new root
            // can change the filter.
            check_unmarked = resolved.root == dir
                && (!unpruned.static_patterns.is_empty() || unpruned.has_dynamic);
        }
        queues.push(RootQueue {
            queue: VecDeque::from([ScanItem {
                root_idx,
                dir,
                depth: 0,
                check_unmarked,
                rule_only: false,
            }]),
            deferred: VecDeque::new(),
        });
        unpruned_list.push(unpruned);
    }
    scan_nested_model_filters(queues, &unpruned_list, home.as_deref(), host, deadline)
}

struct ScanItem {
    root_idx: usize,
    dir: PathBuf,
    depth: usize,
    check_unmarked: bool,
    rule_only: bool,
}

struct RootQueue {
    queue: VecDeque<ScanItem>,
    deferred: VecDeque<ScanItem>,
}

#[derive(Default)]
struct Unpruned {
    static_patterns: Vec<CompiledPattern>,
    dynamic_patterns: Vec<String>,
    has_dynamic: bool,
    rule_sources: Vec<String>,
}

impl Unpruned {
    fn allows_static(&self, sub: &Path, windows: bool) -> bool {
        if self.static_patterns.is_empty() {
            return false;
        }
        let sub_text = sub.to_string_lossy();
        let norm = normalize_cow(&sub_text, windows);
        let segs: Vec<&str> = norm.split('/').collect();
        self.static_patterns
            .iter()
            .any(|p| p.may_match_tree_segs(&segs))
    }

    fn matches_unmarked(&self, dir: &Path, home: Option<&str>, host: &Host) -> bool {
        if self.static_patterns.is_empty() && self.dynamic_patterns.is_empty() {
            return false;
        }
        let dir_text = dir.to_string_lossy();
        let norm = normalize_cow(&dir_text, host.windows);
        let segs: Vec<&str> = norm.split('/').collect();
        if self.static_patterns.iter().any(|p| p.matches_segs(&segs)) {
            return true;
        }
        if self.dynamic_patterns.is_empty() {
            return false;
        }
        let ctx = Context {
            home,
            root: &dir_text,
            git_root: &dir_text,
            var: &*host.var,
        };
        self.dynamic_patterns
            .iter()
            .any(|raw| matches_against_segs(&expand(raw, &ctx), &segs, host.windows))
    }

    fn matches_rule_source(&self, source: Option<&str>) -> bool {
        source.is_some_and(|s| self.rule_sources.iter().any(|rs| rs == s))
    }
}

/// Standard Cache Directory Tagging header (<https://bford.info/cachedir/>), written by Cargo
/// (`target/CACHEDIR.TAG`), pytest, mypy, ruff, and similar build/cache tools.
const CACHEDIR_TAG_SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

fn is_valid_cachedir_tag(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; CACHEDIR_TAG_SIGNATURE.len()];
    file.read_exact(&mut buf).is_ok() && buf == *CACHEDIR_TAG_SIGNATURE
}

fn same_path_entry(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        matches!(
            (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)),
            (Ok(ma), Ok(mb)) if ma.dev() == mb.dev() && ma.ino() == mb.ino()
        )
    }
    #[cfg(not(unix))]
    {
        let _ = a;
        std::fs::symlink_metadata(b).is_ok()
    }
}

fn entry_matches_name(
    parent: &Path,
    entry_path: &Path,
    name: &str,
    canonical: &str,
    windows: bool,
) -> bool {
    if name == canonical {
        return true;
    }
    name.eq_ignore_ascii_case(canonical)
        && (windows || same_path_entry(entry_path, &parent.join(canonical)))
}

fn dir_matches_name(dir: &Path, canonical: &str, windows: bool) -> bool {
    let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name == canonical {
        return true;
    }
    name.eq_ignore_ascii_case(canonical)
        && (windows
            || dir
                .parent()
                .is_some_and(|parent| same_path_entry(dir, &parent.join(canonical))))
}

#[derive(Clone, Copy)]
enum DirKind {
    Other,
    NodeModules,
    Hg,
    Svn,
}

impl DirKind {
    fn of(dir: &Path, windows: bool) -> Self {
        if dir_matches_name(dir, "node_modules", windows) {
            Self::NodeModules
        } else if dir_matches_name(dir, ".hg", windows) {
            Self::Hg
        } else if dir_matches_name(dir, ".svn", windows) {
            Self::Svn
        } else {
            Self::Other
        }
    }
}

fn is_generated_or_vcs_marker(
    dir: &Path,
    entry: &std::fs::DirEntry,
    name_str: &str,
    kind: std::fs::FileType,
    dir_kind: DirKind,
    windows: bool,
) -> bool {
    // Per https://bford.info/cachedir/, a cache tag must be a regular file (never a symlink).
    if kind.is_file() && name_str.eq_ignore_ascii_case("CACHEDIR.TAG") {
        let entry_path = entry.path();
        if entry_matches_name(dir, &entry_path, name_str, "CACHEDIR.TAG", windows)
            && is_valid_cachedir_tag(&entry_path)
        {
            return true;
        }
    }
    if kind.is_file()
        && name_str.eq_ignore_ascii_case("pyvenv.cfg")
        && entry_matches_name(dir, &entry.path(), name_str, "pyvenv.cfg", windows)
    {
        return true;
    }
    match dir_kind {
        DirKind::NodeModules => {
            let pkg_file = kind.is_file()
                && [".package-lock.json", ".modules.yaml", ".yarn-integrity"]
                    .iter()
                    .any(|m| {
                        name_str.eq_ignore_ascii_case(m)
                            && entry_matches_name(dir, &entry.path(), name_str, m, windows)
                    });
            let pkg_dir = kind.is_dir()
                && [".bin", ".pnpm", ".cache"].iter().any(|m| {
                    name_str.eq_ignore_ascii_case(m)
                        && entry_matches_name(dir, &entry.path(), name_str, m, windows)
                });
            pkg_file || pkg_dir
        }
        DirKind::Hg => {
            let hg_file = kind.is_file()
                && ["requires", "dirstate"].iter().any(|m| {
                    name_str.eq_ignore_ascii_case(m)
                        && entry_matches_name(dir, &entry.path(), name_str, m, windows)
                });
            let hg_dir = kind.is_dir()
                && name_str.eq_ignore_ascii_case("store")
                && entry_matches_name(dir, &entry.path(), name_str, "store", windows);
            hg_file || hg_dir
        }
        DirKind::Svn => {
            kind.is_file()
                && ["wc.db", "entries"].iter().any(|m| {
                    name_str.eq_ignore_ascii_case(m)
                        && entry_matches_name(dir, &entry.path(), name_str, m, windows)
                })
        }
        DirKind::Other => false,
    }
}

/// Scans one directory, returning `true` when an effective model restriction is found and pushing
/// child directories onto `out_queue` / `out_deferred`.
fn scan_one_dir(
    item: ScanItem,
    unpruned: &Unpruned,
    home: Option<&str>,
    host: &Host,
    out_queue: &mut Vec<ScanItem>,
    out_deferred: &mut Vec<ScanItem>,
) -> bool {
    let ScanItem {
        root_idx,
        dir,
        depth,
        check_unmarked,
        rule_only,
    } = item;
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return false;
    };
    let check_generated = depth > 0;
    let dir_kind = if check_generated {
        DirKind::of(&dir, host.windows)
    } else {
        DirKind::Other
    };

    let mut child_dirs: Vec<PathBuf> = Vec::new();
    let mut marks_root = false;
    let mut generated_or_vcs = false;

    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            if !kind.is_symlink() && kind.is_dir() {
                child_dirs.push(entry.path());
            }
            continue;
        };

        if name_str.starts_with('.') {
            if name_str == PROJECT_FILE || name_str == LOCAL_FILE {
                marks_root |= kind.is_file() || (kind.is_symlink() && entry.path().is_file());
                continue;
            }
            if name_str.eq_ignore_ascii_case(PROJECT_FILE) {
                let entry_path = entry.path();
                let canonical = dir.join(PROJECT_FILE);
                if same_path_entry(&entry_path, &canonical) && canonical.is_file() {
                    marks_root = true;
                    continue;
                }
            } else if name_str.eq_ignore_ascii_case(LOCAL_FILE) {
                let entry_path = entry.path();
                let canonical = dir.join(LOCAL_FILE);
                if same_path_entry(&entry_path, &canonical) && canonical.is_file() {
                    marks_root = true;
                    continue;
                }
            } else if name_str == ".git" {
                marks_root |= !kind.is_symlink() || entry.path().exists();
                continue;
            } else if name_str.eq_ignore_ascii_case(".git") {
                let entry_path = entry.path();
                let canonical = dir.join(".git");
                if same_path_entry(&entry_path, &canonical)
                    && (!kind.is_symlink() || canonical.exists())
                {
                    marks_root = true;
                    continue;
                }
            }
        }

        if check_generated
            && !generated_or_vcs
            && is_generated_or_vcs_marker(&dir, &entry, name_str, kind, dir_kind, host.windows)
        {
            generated_or_vcs = true;
        }

        if !kind.is_symlink() && kind.is_dir() {
            child_dirs.push(entry.path());
        }
    }

    if depth > 0 && (marks_root || (check_unmarked && unpruned.matches_unmarked(&dir, home, host)))
    {
        let env = resolve(&dir, host);
        if !env.models.filter.is_all()
            && (!rule_only || unpruned.matches_rule_source(env.models.source.as_deref()))
        {
            return true;
        }
    }

    let child_check = check_unmarked && !marks_root;
    // Directories verified as caches (`CACHEDIR.TAG`), virtualenvs (`pyvenv.cfg`),
    // package-manager `node_modules`, or `.hg`/`.svn` internals (without their own `.git`
    // or `.hookah*.toml` root marker) are pruned unless a `[[project]]` rule can match
    // below them, in which case they are only probed in `rule_only` mode.
    if generated_or_vcs && !marks_root {
        for sub in child_dirs {
            if unpruned.allows_static(&sub, host.windows) {
                out_queue.push(ScanItem {
                    root_idx,
                    dir: sub,
                    depth: depth + 1,
                    check_unmarked: child_check,
                    rule_only: true,
                });
            } else if unpruned.has_dynamic {
                out_deferred.push(ScanItem {
                    root_idx,
                    dir: sub,
                    depth: depth + 1,
                    check_unmarked: child_check,
                    rule_only: true,
                });
            }
        }
    } else {
        for sub in child_dirs {
            out_queue.push(ScanItem {
                root_idx,
                dir: sub,
                depth: depth + 1,
                check_unmarked: child_check,
                rule_only,
            });
        }
    }
    false
}

struct SharedQueues {
    roots: Vec<RootQueue>,
    next_root: usize,
    active_workers: usize,
    draining_deferred: bool,
}

impl SharedQueues {
    fn has_normal(&self) -> bool {
        self.roots.iter().any(|r| !r.queue.is_empty())
    }

    fn has_deferred(&self) -> bool {
        self.roots.iter().any(|r| !r.deferred.is_empty())
    }

    fn pop_batch(&mut self, from_deferred: bool, max: usize, out: &mut Vec<ScanItem>) {
        let len = self.roots.len();
        if len == 0 {
            return;
        }
        while out.len() < max {
            let mut popped = false;
            for _ in 0..len {
                let idx = self.next_root % len;
                self.next_root = (idx + 1) % len;
                let item = if from_deferred {
                    self.roots[idx].deferred.pop_front()
                } else {
                    self.roots[idx].queue.pop_front()
                };
                if let Some(item) = item {
                    out.push(item);
                    popped = true;
                    break;
                }
            }
            if !popped {
                break;
            }
        }
    }

    fn push_all(&mut self, normal: &mut Vec<ScanItem>, deferred: &mut Vec<ScanItem>) {
        for item in normal.drain(..) {
            self.roots[item.root_idx].queue.push_back(item);
        }
        for item in deferred.drain(..) {
            self.roots[item.root_idx].deferred.push_back(item);
        }
    }
}

fn scan_nested_model_filters(
    mut queues: Vec<RootQueue>,
    unpruned: &[Unpruned],
    home: Option<&str>,
    host: &Host,
    deadline: Option<Instant>,
) -> TreeFilterScan {
    // Run a short single-threaded round-robin BFS warmup so typical small workspaces and
    // shallow multi-root filters finish with zero thread-spawn overhead.
    const WARMUP_DIRS: usize = 64;
    const BATCH_SIZE: usize = 16;

    let mut out_queue = Vec::new();
    let mut out_deferred = Vec::new();
    let mut visited = 0usize;
    let mut next_root = 0usize;
    let root_count = queues.len();

    while visited < WARMUP_DIRS {
        let use_deferred = queues.iter().all(|r| r.queue.is_empty());
        let mut next = None;
        for _ in 0..root_count {
            let idx = next_root % root_count;
            next_root = (idx + 1) % root_count;
            let popped = if use_deferred {
                queues[idx].deferred.pop_front()
            } else {
                queues[idx].queue.pop_front()
            };
            if popped.is_some() {
                next = popped;
                break;
            }
        }
        let Some(item) = next else {
            return TreeFilterScan::None;
        };
        if let Some(limit) = deadline
            && (visited & 0x3f) == 0
            && Instant::now() >= limit
        {
            return TreeFilterScan::TimedOut;
        }
        visited += 1;
        let root_idx = item.root_idx;
        if scan_one_dir(
            item,
            &unpruned[root_idx],
            home,
            host,
            &mut out_queue,
            &mut out_deferred,
        ) {
            return TreeFilterScan::Found;
        }
        for child in out_queue.drain(..) {
            queues[child.root_idx].queue.push_back(child);
        }
        for child in out_deferred.drain(..) {
            queues[child.root_idx].deferred.push_back(child);
        }
    }

    if let Some(limit) = deadline
        && Instant::now() >= limit
    {
        return TreeFilterScan::TimedOut;
    }

    let workers = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .clamp(1, 8);

    if workers <= 1 {
        loop {
            let use_deferred = queues.iter().all(|r| r.queue.is_empty());
            let mut next = None;
            for _ in 0..root_count {
                let idx = next_root % root_count;
                next_root = (idx + 1) % root_count;
                let popped = if use_deferred {
                    queues[idx].deferred.pop_front()
                } else {
                    queues[idx].queue.pop_front()
                };
                if popped.is_some() {
                    next = popped;
                    break;
                }
            }
            let Some(item) = next else {
                return TreeFilterScan::None;
            };
            if let Some(limit) = deadline
                && (visited & 0x3f) == 0
                && Instant::now() >= limit
            {
                return TreeFilterScan::TimedOut;
            }
            visited += 1;
            let root_idx = item.root_idx;
            if scan_one_dir(
                item,
                &unpruned[root_idx],
                home,
                host,
                &mut out_queue,
                &mut out_deferred,
            ) {
                return TreeFilterScan::Found;
            }
            for child in out_queue.drain(..) {
                queues[child.root_idx].queue.push_back(child);
            }
            for child in out_deferred.drain(..) {
                queues[child.root_idx].deferred.push_back(child);
            }
        }
    }

    let shared = Mutex::new(SharedQueues {
        roots: queues,
        next_root,
        active_workers: 0,
        draining_deferred: false,
    });
    let cv = Condvar::new();
    let found = AtomicBool::new(false);
    let timed_out = AtomicBool::new(false);

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                let mut batch = Vec::with_capacity(BATCH_SIZE);
                let mut local_queue = Vec::new();
                let mut local_deferred = Vec::new();
                loop {
                    batch.clear();
                    {
                        let mut guard = shared
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        loop {
                            if found.load(Ordering::Relaxed) || timed_out.load(Ordering::Relaxed) {
                                return;
                            }
                            if guard.has_normal() {
                                guard.draining_deferred = false;
                                guard.pop_batch(false, BATCH_SIZE, &mut batch);
                                guard.active_workers += 1;
                                break;
                            }
                            if guard.draining_deferred && guard.has_deferred() {
                                guard.pop_batch(true, BATCH_SIZE, &mut batch);
                                guard.active_workers += 1;
                                break;
                            }
                            if guard.active_workers == 0 {
                                if guard.has_deferred() {
                                    guard.draining_deferred = true;
                                    guard.pop_batch(true, BATCH_SIZE, &mut batch);
                                    guard.active_workers += 1;
                                    cv.notify_all();
                                    break;
                                }
                                cv.notify_all();
                                return;
                            }
                            guard = cv
                                .wait(guard)
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                        }
                    }

                    let mut hit_found = false;
                    let mut hit_timeout = false;
                    for item in batch.drain(..) {
                        if found.load(Ordering::Relaxed) || timed_out.load(Ordering::Relaxed) {
                            break;
                        }
                        if let Some(limit) = deadline
                            && Instant::now() >= limit
                        {
                            hit_timeout = true;
                            break;
                        }
                        let root_idx = item.root_idx;
                        if scan_one_dir(
                            item,
                            &unpruned[root_idx],
                            home,
                            host,
                            &mut local_queue,
                            &mut local_deferred,
                        ) {
                            hit_found = true;
                            break;
                        }
                    }

                    let mut guard = shared
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.active_workers -= 1;
                    if hit_found {
                        found.store(true, Ordering::Relaxed);
                        cv.notify_all();
                        return;
                    }
                    if hit_timeout {
                        timed_out.store(true, Ordering::Relaxed);
                        cv.notify_all();
                        return;
                    }
                    if !local_queue.is_empty() || !local_deferred.is_empty() {
                        guard.push_all(&mut local_queue, &mut local_deferred);
                        cv.notify_all();
                    } else if guard.active_workers == 0 {
                        cv.notify_all();
                    }
                }
            });
        }
    });

    if found.load(Ordering::Relaxed) {
        TreeFilterScan::Found
    } else if timed_out.load(Ordering::Relaxed) {
        TreeFilterScan::TimedOut
    } else {
        TreeFilterScan::None
    }
}

/// Reads one config file; records it in `out.files`, or a warning when it is unusable. A file
/// that does not exist is silent.
fn load(path: &Path, out: &mut ProjectEnv) -> Option<file::ConfigFile> {
    let text_of = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            out.warnings
                .push(format!("{}: cannot read: {e}; ignoring it", text(path)));
            return None;
        }
    };
    match file::parse(&text_of) {
        Ok(parsed) => {
            out.files.push(path.to_path_buf());
            Some(parsed)
        }
        Err(e) => {
            out.warnings
                .push(format!("{}: {e}; ignoring it", text(path)));
            None
        }
    }
}

/// `(config root, git root)` for a directory; see the module docs.
fn roots(dir: &Path) -> (PathBuf, PathBuf) {
    let mut config_root: Option<&Path> = None;
    let mut git_root: Option<&Path> = None;
    for ancestor in dir.ancestors() {
        if config_root.is_none()
            && (ancestor.join(PROJECT_FILE).is_file() || ancestor.join(LOCAL_FILE).is_file())
        {
            config_root = Some(ancestor);
        }
        if ancestor.join(".git").exists() {
            git_root = Some(ancestor);
            break;
        }
    }
    let root = config_root.or(git_root).unwrap_or(dir);
    (root.to_path_buf(), git_root.unwrap_or(root).to_path_buf())
}

fn text(path: &Path) -> String {
    path.display().to_string()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    /// A scratch directory, canonical, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "hookah-env-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dunce::canonicalize(dir).unwrap())
        }

        fn write(&self, rel: &str, text: &str) -> PathBuf {
            let path = self.0.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn host(vars: &[(&str, &str)], windows: bool) -> Host {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        Host {
            var: Box::new(move |name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())),
            windows,
        }
    }

    fn value<'a>(env: &'a ProjectEnv, key: &str) -> Option<&'a str> {
        env.entries
            .iter()
            .find(|e| e.key == key)
            .map(|e| e.value.as_str())
    }

    #[test]
    fn user_config_location_follows_the_platform() {
        let unix = |vars: &[(&str, &str)]| host(vars, false).user_config();
        // `Path::is_absolute` follows the OS running the tests, so the absolute paths here are
        // spelled for it: `/c` on Unix, `C:/c` on Windows.
        let a = |p: &str| {
            if cfg!(windows) {
                format!("C:{p}")
            } else {
                p.to_string()
            }
        };
        assert_eq!(
            unix(&[("HOOKAH_CONFIG", a("/c/h.toml").as_str()), ("HOME", "/h")]),
            Some(PathBuf::from(a("/c/h.toml")))
        );
        assert_eq!(
            unix(&[("XDG_CONFIG_HOME", a("/x").as_str()), ("HOME", "/h")]),
            Some(PathBuf::from(a("/x")).join("hookah").join("config.toml"))
        );
        assert_eq!(
            unix(&[("XDG_CONFIG_HOME", "rel"), ("HOME", "/h")]),
            Some(
                PathBuf::from("/h")
                    .join(".config")
                    .join("hookah")
                    .join("config.toml")
            )
        );
        assert_eq!(
            unix(&[("HOOKAH_CONFIG", "rel"), ("HOME", "/h")]),
            Some(
                PathBuf::from("/h")
                    .join(".config")
                    .join("hookah")
                    .join("config.toml")
            )
        );
        assert_eq!(unix(&[("HOME", "")]), None);
        assert_eq!(unix(&[]), None);
    }

    #[test]
    fn user_config_location_on_windows() {
        let win = |vars: &[(&str, &str)]| host(vars, true).user_config();
        // `is_absolute` is OS specific, so only assert what holds on the running OS.
        if cfg!(windows) {
            assert_eq!(
                win(&[("APPDATA", "C:\\A")]),
                Some(PathBuf::from("C:\\A\\hookah\\config.toml"))
            );
        }
        assert_eq!(
            win(&[("USERPROFILE", "U")]),
            Some(
                PathBuf::from("U")
                    .join("AppData")
                    .join("Roaming")
                    .join("hookah")
                    .join("config.toml")
            )
        );
        assert_eq!(win(&[("HOME", "/h")]), None, "HOME is not a Windows home");
    }

    #[test]
    fn no_config_means_no_env() {
        let t = Scratch::new();
        let env = resolve(&t.0, &host(&[], false));
        assert!(env.entries.is_empty() && env.files.is_empty() && env.warnings.is_empty());
        assert_eq!(env.root, t.0);
        assert_eq!(env.git_root, t.0);
    }

    #[test]
    fn layers_override_in_order() {
        let t = Scratch::new();
        t.write(
            PROJECT_FILE,
            "[env]\nA = \"shared\"\nB = \"shared\"\nC = \"shared\"\n",
        );
        t.write(LOCAL_FILE, "[env]\nB = \"local\"\nC = \"local\"\n");
        let user = t.write(
            "user.toml",
            &format!(
                "[[project]]\npath = {:?}\n[project.env]\nC = \"user\"\n[[project]]\npath = \"/elsewhere\"\n[project.env]\nA = \"nope\"\n",
                t.0.display().to_string()
            ),
        );
        let cfg = user.display().to_string();
        let env = resolve(&t.0, &host(&[("HOOKAH_CONFIG", &cfg)], false));
        assert_eq!(value(&env, "A"), Some("shared"));
        assert_eq!(value(&env, "B"), Some("local"));
        assert_eq!(value(&env, "C"), Some("user"));
        assert_eq!(env.files.len(), 3);
        let source = |k: &str| {
            env.entries
                .iter()
                .find(|e| e.key == k)
                .unwrap()
                .source
                .clone()
        };
        assert!(source("A").ends_with(PROJECT_FILE));
        assert!(source("B").ends_with(LOCAL_FILE));
        assert!(source("C").contains("[[project]]"));
        let keys: Vec<_> = env.entries.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(keys, ["A", "B", "C"]);
        assert_eq!(env.pairs()[0], ("A".to_string(), "shared".to_string()));
    }

    #[test]
    fn later_project_sections_win_and_globs_match() {
        let t = Scratch::new();
        let base = t.0.display().to_string().replace('\\', "/");
        let user = t.write(
            "user.toml",
            &format!(
                "[[project]]\npath = \"{base}/**\"\n[project.env]\nK = \"first\"\nONLY = \"x\"\n[[project]]\npath = \"{base}\"\n[project.env]\nK = \"second\"\n"
            ),
        );
        let cfg = user.display().to_string();
        let env = resolve(&t.0, &host(&[("HOOKAH_CONFIG", &cfg)], cfg!(windows)));
        assert_eq!(value(&env, "K"), Some("second"));
        assert_eq!(value(&env, "ONLY"), Some("x"));
    }

    #[test]
    fn values_are_expanded_with_the_root_home_and_environment() {
        let t = Scratch::new();
        t.write(
            LOCAL_FILE,
            "[env]\nS = \"-s {root}/ci/settings.xml\"\nH = \"~/jdk\"\nP = \"{root}/bin:${PATH}\"\nG = \"{git_root}\"\n",
        );
        let env = resolve(&t.0, &host(&[("HOME", "/home/u"), ("PATH", "/bin")], false));
        let root = t.0.display().to_string();
        assert_eq!(
            value(&env, "S"),
            Some(format!("-s {root}/ci/settings.xml").as_str())
        );
        assert_eq!(value(&env, "H"), Some("/home/u/jdk"));
        assert_eq!(value(&env, "P"), Some(format!("{root}/bin:/bin").as_str()));
        assert_eq!(value(&env, "G"), Some(root.as_str()));
    }

    #[test]
    fn the_root_is_found_upwards_and_stops_at_the_git_root() {
        let t = Scratch::new();
        fs::create_dir_all(t.0.join("repo/.git")).unwrap();
        fs::create_dir_all(t.0.join("repo/mod/src")).unwrap();
        t.write(PROJECT_FILE, "[env]\nOUTSIDE = \"1\"\n");
        t.write("repo/.hookah.toml", "[env]\nREPO = \"1\"\n");
        let deep = t.0.join("repo/mod/src");
        let env = resolve(&deep, &host(&[], false));
        assert_eq!(env.root, t.0.join("repo"));
        assert_eq!(env.git_root, t.0.join("repo"));
        assert_eq!(value(&env, "REPO"), Some("1"));
        assert_eq!(value(&env, "OUTSIDE"), None);

        t.write("repo/mod/.hookah.local.toml", "[env]\nMOD = \"1\"\n");
        let env = resolve(&deep, &host(&[], false));
        assert_eq!(env.root, t.0.join("repo/mod"));
        assert_eq!(env.git_root, t.0.join("repo"));
        assert_eq!(value(&env, "MOD"), Some("1"));
        assert_eq!(value(&env, "REPO"), None, "the nearest root wins");

        fs::remove_file(t.0.join("repo/mod/.hookah.local.toml")).unwrap();
        fs::remove_file(t.0.join("repo/.hookah.toml")).unwrap();
        let env = resolve(&deep, &host(&[], false));
        assert_eq!(env.root, t.0.join("repo"), "no file: the git root");
    }

    #[test]
    fn a_broken_file_is_skipped_with_a_warning() {
        let t = Scratch::new();
        t.write(PROJECT_FILE, "[env\n");
        t.write(LOCAL_FILE, "[env]\nOK = \"1\"\n");
        let env = resolve(&t.0, &host(&[], false));
        assert_eq!(value(&env, "OK"), Some("1"));
        assert_eq!(env.warnings.len(), 1);
        assert!(env.warnings[0].contains(PROJECT_FILE));
        assert!(env.warnings[0].ends_with("ignoring it"));
        assert_eq!(env.files.len(), 1);
    }

    #[test]
    fn models_follow_precedence_and_env_override() {
        let t = Scratch::new();
        let user = t.write(
            "user.toml",
            &format!(
                "models = [\"global-*\"]\n[[project]]\npath = {:?}\nmodels = [\"section-*\"]\n",
                t.0.display().to_string()
            ),
        );
        let cfg = user.display().to_string();

        // Only user global default (when no [[project]] matches).
        let other = Scratch::new();
        let resolved = resolve(&other.0, &host(&[("HOOKAH_CONFIG", &cfg)], false));
        assert_eq!(
            resolved.models.filter,
            ModelFilter::Only(vec!["global-*".into()])
        );
        assert_eq!(resolved.models.source.as_deref(), Some(cfg.as_str()));

        // .hookah.toml beats user global default.
        other.write(PROJECT_FILE, "models = [\"project-*\"]\n");
        let resolved = resolve(&other.0, &host(&[("HOOKAH_CONFIG", &cfg)], false));
        assert_eq!(
            resolved.models.filter,
            ModelFilter::Only(vec!["project-*".into()])
        );
        assert!(resolved.models.source.unwrap().ends_with(PROJECT_FILE));

        // .hookah.local.toml beats .hookah.toml (and "*" resets to All).
        other.write(LOCAL_FILE, "models = [\"*\"]\n");
        let resolved = resolve(&other.0, &host(&[("HOOKAH_CONFIG", &cfg)], false));
        assert_eq!(resolved.models.filter, ModelFilter::All);
        assert!(resolved.models.source.unwrap().ends_with(LOCAL_FILE));

        // Matching [[project]] section beats .hookah.local.toml.
        t.write(LOCAL_FILE, "models = [\"local-*\"]\n");
        let resolved = resolve(&t.0, &host(&[("HOOKAH_CONFIG", &cfg)], false));
        assert_eq!(
            resolved.models.filter,
            ModelFilter::Only(vec!["section-*".into()])
        );
        assert!(resolved.models.source.unwrap().contains("[[project]]"));

        // HOOKAH_MODELS beats every config file; blank HOOKAH_MODELS is ignored.
        let resolved = resolve(
            &t.0,
            &host(
                &[
                    ("HOOKAH_CONFIG", &cfg),
                    (MODELS_VAR, " claude-sonnet-* , gpt-5 "),
                ],
                false,
            ),
        );
        assert_eq!(
            resolved.models.filter,
            ModelFilter::Only(vec!["claude-sonnet-*".into(), "gpt-5".into()])
        );
        assert_eq!(resolved.models.source.as_deref(), Some(MODELS_VAR));

        let blank = resolve(
            &t.0,
            &host(&[("HOOKAH_CONFIG", &cfg), (MODELS_VAR, " , ")], false),
        );
        assert_eq!(
            blank.models.filter,
            ModelFilter::Only(vec!["section-*".into()])
        );
    }

    #[test]
    fn an_unreadable_file_is_a_warning_not_a_failure() {
        let t = Scratch::new();
        fs::create_dir_all(t.0.join(PROJECT_FILE)).unwrap();
        fs::create_dir_all(t.0.join(".git")).unwrap();
        let env = resolve(&t.0, &host(&[], false));
        assert_eq!(env.warnings.len(), 1, "{:?}", env.warnings);
        assert!(env.warnings[0].contains("cannot read"));
    }

    #[test]
    fn a_deep_unfiltered_tree_has_no_model_filter_while_deep_and_wide_filters_are_found() {
        let t = Scratch::new();
        let deep = t.0.join("d/".repeat(66));
        fs::create_dir_all(&deep).unwrap();
        let h = host(&[], false);

        assert!(!has_model_filter_in_tree(&t.0, &h));

        // A real filter at depth 65+ is found rather than dropped at an arbitrary depth cap.
        fs::write(deep.join(PROJECT_FILE), "models = [\"gpt-5\"]\n").unwrap();
        assert!(has_model_filter_in_tree(&t.0, &h));
    }

    #[test]
    fn a_wide_tree_finds_a_filtered_project_past_2048_sibling_directories() {
        let t = Scratch::new();
        for i in 0..2_060 {
            fs::create_dir(t.0.join(format!("d{i:04}"))).unwrap();
        }
        let h = host(&[], false);
        assert!(!has_model_filter_in_tree(&t.0, &h));

        t.write("z-filtered/.hookah.toml", "models = [\"gpt-5\"]\n");
        assert!(has_model_filter_in_tree(&t.0, &h));
    }

    #[test]
    fn explicit_user_project_rule_under_pruned_dir_name_is_detected() {
        let t = Scratch::new();
        let out_dir = t.0.join("out");
        fs::create_dir(&out_dir).unwrap();
        let pattern = out_dir.to_string_lossy().replace('\\', "/");
        let mixed = format!("{}\\out", t.0.to_string_lossy().replace('\\', "/"));

        for pat in [&pattern, &mixed] {
            let restriction = format!("[[project]]\npath = {pat:?}\nmodels = [\"gpt-5\"]\n");
            let config = t.write("user.toml", &restriction);
            let h = host(&[(CONFIG_VAR, &config.to_string_lossy())], cfg!(windows));

            assert!(has_model_filter_in_tree(&t.0, &h), "pattern {pat}");

            // A later section overriding the same directory back to `"*"` disables detection.
            fs::write(
                &config,
                format!("{restriction}[[project]]\npath = {pattern:?}\nmodels = [\"*\"]\n"),
            )
            .unwrap();
            assert!(!has_model_filter_in_tree(&t.0, &h), "override {pat}");
        }
    }

    #[test]
    fn git_workspace_detects_nested_project_under_explicit_pruned_prefix() {
        let t = Scratch::new();
        fs::create_dir(t.0.join(".git")).unwrap();
        let tool_dir = t.0.join("out").join("tool");
        fs::create_dir_all(&tool_dir).unwrap();

        let root_slash = t.0.to_string_lossy().replace('\\', "/");
        let out_slash = format!("{root_slash}/out");
        let out_mixed = format!("{root_slash}\\out");
        let tool_slash = format!("{root_slash}/out/tool");
        let glob_pattern = format!("{root_slash}/*/tool");

        // Without a nested root marker, `out/tool` resolves against the unrestricted Git root.
        let config = t.write(
            "user.toml",
            &format!("[[project]]\npath = {out_slash:?}\nmodels = [\"gemini-*\"]\n"),
        );
        let h = host(&[(CONFIG_VAR, &config.to_string_lossy())], cfg!(windows));
        assert!(!has_model_filter_in_tree(&t.0, &h));

        // Once `out/tool/.hookah.toml` marks a nested root, literal, mixed-separator, glob, and
        // `{git_root}` rules pointing into `out` are all detected.
        t.write("out/tool/.hookah.toml", "");
        for pat in [&out_slash, &out_mixed, &glob_pattern, "{git_root}/out"] {
            let restriction = format!("[[project]]\npath = {pat:?}\nmodels = [\"gemini-*\"]\n");
            fs::write(&config, &restriction).unwrap();
            assert!(has_model_filter_in_tree(&t.0, &h), "pattern {pat}");

            // A later `models = ["*"]` override for the nested project clears detection.
            fs::write(
                &config,
                format!("{restriction}[[project]]\npath = {tool_slash:?}\nmodels = [\"*\"]\n"),
            )
            .unwrap();
            assert!(!has_model_filter_in_tree(&t.0, &h), "override {pat}");
        }

        // A `{git_root}/tool` rule also reaches a nested Git checkout rooted inside `out/`.
        fs::create_dir(t.0.join("out").join(".git")).unwrap();
        let nested_rule = "[[project]]\npath = \"{git_root}/tool\"\nmodels = [\"gemini-*\"]\n";
        fs::write(&config, nested_rule).unwrap();
        assert!(has_model_filter_in_tree(&t.0, &h));
        fs::write(
            &config,
            format!("{nested_rule}[[project]]\npath = {tool_slash:?}\nmodels = [\"*\"]\n"),
        )
        .unwrap();
        assert!(!has_model_filter_in_tree(&t.0, &h));
    }

    #[test]
    fn nested_source_projects_under_common_build_or_output_names_are_detected() {
        // Plain source directories named `build`, `dist`, `out`, `vendor`, `bin`, `target`
        // (without `CACHEDIR.TAG`), or `venv` (without `pyvenv.cfg`) are never pruned by name.
        for dir in ["build", "dist", "out", "vendor", "bin", "target", "venv"] {
            let t = Scratch::new();
            t.write(
                &format!("{dir}/component/.hookah.toml"),
                "models = [\"gemini-*\"]\n",
            );
            assert!(
                has_model_filter_in_tree(&t.0, &host(&[], false)),
                "plain {dir}/component"
            );
        }

        // Verified cache directories (`CACHEDIR.TAG`) and Python virtualenvs (`pyvenv.cfg`) are
        // pruned unless they carry their own root marker (`.git` / `.hookah*.toml`) or a matching
        // `[[project]]` rule.
        let cached = Scratch::new();
        cached.write(
            "target/CACHEDIR.TAG",
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        );
        cached.write("target/dep/.hookah.toml", "models = [\"gemini-*\"]\n");
        assert!(!has_model_filter_in_tree(&cached.0, &host(&[], false)));

        // A `CACHEDIR.TAG` without the standard signature does not prune the directory.
        cached.write("target/CACHEDIR.TAG", "not a cache tag\n");
        assert!(has_model_filter_in_tree(&cached.0, &host(&[], false)));

        // Per https://bford.info/cachedir/, a symlinked `CACHEDIR.TAG` is not a valid cache tag.
        #[cfg(unix)]
        {
            let linked = Scratch::new();
            let real_tag = linked.write(
                "real-tag.txt",
                "Signature: 8a477f597d28d172789f06886806bc55\n",
            );
            linked.write("build/component/.hookah.toml", "models = [\"gemini-*\"]\n");
            std::os::unix::fs::symlink(&real_tag, linked.0.join("build/CACHEDIR.TAG")).unwrap();
            assert!(has_model_filter_in_tree(&linked.0, &host(&[], false)));
        }

        // Global model filter detection works without a workspace path.
        assert!(!has_global_model_filter(&host(&[], false)));
        assert!(!has_global_model_filter(&host(&[(MODELS_VAR, "*")], false)));
        assert!(has_global_model_filter(&host(
            &[(MODELS_VAR, "gemini-*")],
            false
        )));
        let user_cfg = cached.write("global-user.toml", "models = [\"gemini-*\"]\n");
        assert!(has_global_model_filter(&host(
            &[(CONFIG_VAR, &user_cfg.to_string_lossy())],
            false
        )));
        assert!(!has_global_model_filter(&host(
            &[(CONFIG_VAR, &user_cfg.to_string_lossy()), (MODELS_VAR, "*"),],
            false
        )));

        let venv = Scratch::new();
        venv.write(".venv/pyvenv.cfg", "home = /usr/bin\n");
        venv.write(".venv/lib/pkg/.hookah.toml", "models = [\"gemini-*\"]\n");
        assert!(!has_model_filter_in_tree(&venv.0, &host(&[], false)));

        // Direct and inherited filters under nested Git checkouts named `bin`, `build`, or
        // `target` (even when `CACHEDIR.TAG` is present) are detected.
        for nested in ["bin", "build", "target"] {
            let direct = Scratch::new();
            fs::create_dir_all(direct.0.join(nested).join(".git")).unwrap();
            if nested == "target" {
                direct.write(
                    "target/CACHEDIR.TAG",
                    "Signature: 8a477f597d28d172789f06886806bc55\n",
                );
            }
            direct.write(
                &format!("{nested}/tool/.hookah.toml"),
                "models = [\"gemini-*\"]\n",
            );
            assert!(
                has_model_filter_in_tree(&direct.0, &host(&[], false)),
                "direct {nested}"
            );

            let inherited = Scratch::new();
            inherited.write(PROJECT_FILE, "models = [\"*\"]\n");
            fs::create_dir_all(inherited.0.join(nested).join(".git")).unwrap();
            inherited.write(&format!("{nested}/tool/.hookah.toml"), "");
            let cfg = inherited.write("user.toml", "models = [\"gemini-*\"]\n");
            let h = host(&[(CONFIG_VAR, &cfg.to_string_lossy())], false);
            assert!(
                has_model_filter_in_tree(&inherited.0, &h),
                "inherited {nested}"
            );
        }
    }

    #[test]
    fn uppercase_marker_and_skipped_dir_match_filesystem_case_sensitivity() {
        let t = Scratch::new();
        fs::create_dir_all(t.0.join("build/.git")).unwrap();
        t.write("build/tool/.HOOKAH.TOML", "models = [\"gemini-*\"]\n");
        let h = host(&[], cfg!(windows));
        let resolved_restricted = !resolve(&t.0.join("build/tool"), &h).models.filter.is_all();
        assert_eq!(has_model_filter_in_tree(&t.0, &h), resolved_restricted);

        let mixed_dep = Scratch::new();
        mixed_dep.write("Node_Modules/.package-lock.json", "{}");
        mixed_dep.write("Node_Modules/dep/.hookah.toml", "models = [\"gemini-*\"]\n");
        let aliased_to_lower = same_path_entry(
            &mixed_dep.0.join("Node_Modules"),
            &mixed_dep.0.join("node_modules"),
        );
        assert_eq!(
            has_model_filter_in_tree(&mixed_dep.0, &h),
            !aliased_to_lower
        );
    }

    #[test]
    fn dynamic_git_root_rule_finds_deep_checkouts_without_unpruning_unrelated_dependencies() {
        let t = Scratch::new();
        fs::create_dir(t.0.join(".git")).unwrap();
        t.write("node_modules/.package-lock.json", "{}");
        fs::create_dir_all(t.0.join("node_modules/dep/.git")).unwrap();
        t.write("node_modules/dep/.hookah.toml", "models = [\"gemini-*\"]\n");
        let tools_rule = "[[project]]\npath = \"{git_root}/tools\"\nmodels = [\"gemini-*\"]\n";
        let cfg = t.write("user.toml", tools_rule);
        let h = host(&[(CONFIG_VAR, &cfg.to_string_lossy())], cfg!(windows));
        assert!(!has_model_filter_in_tree(&t.0, &h));

        // Possible descendant matches inside `node_modules` (dynamic globs, dynamic literals, or
        // static literals) must not let an unrelated dependency config trigger detection.
        let root_slash = t.0.to_string_lossy().replace('\\', "/");
        let static_nm_tools = format!("{root_slash}/node_modules/tools");
        for pat in [
            "{git_root}/**/tools",
            "{git_root}/node_modules/tools",
            static_nm_tools.as_str(),
        ] {
            fs::write(
                &cfg,
                format!("[[project]]\npath = {pat:?}\nmodels = [\"gemini-*\"]\n"),
            )
            .unwrap();
            assert!(!has_model_filter_in_tree(&t.0, &h), "unrelated {pat}");
        }
        fs::write(&cfg, tools_rule).unwrap();

        // A nested checkout deeper inside a verified cache directory (`target/CACHEDIR.TAG` with
        // `target/sdk/.git`) IS found when `{git_root}/tools` actually matches `target/sdk/tools`,
        // while a later `"*"` override clears it.
        t.write(
            "target/CACHEDIR.TAG",
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        );
        fs::create_dir_all(t.0.join("target/sdk/.git")).unwrap();
        t.write("target/sdk/tools/.hookah.toml", "");
        assert!(has_model_filter_in_tree(&t.0, &h));
        let sdk_tools =
            t.0.join("target/sdk/tools")
                .to_string_lossy()
                .replace('\\', "/");
        fs::write(
            &cfg,
            format!("{tools_rule}[[project]]\npath = {sdk_tools:?}\nmodels = [\"*\"]\n"),
        )
        .unwrap();
        assert!(!has_model_filter_in_tree(&t.0, &h));

        // A dynamic rule targeting a cache directory under a nested Git checkout still finds it
        // without unpruning unrelated `node_modules`.
        let t2 = Scratch::new();
        fs::create_dir(t2.0.join(".git")).unwrap();
        fs::create_dir_all(t2.0.join("build/.git")).unwrap();
        t2.write("build/node_modules/.package-lock.json", "{}");
        t2.write(
            "build/node_modules/dep/.hookah.toml",
            "models = [\"gemini-*\"]\n",
        );
        let cfg2 = t2.write(
            "user.toml",
            "[[project]]\npath = \"{git_root}/target\"\nmodels = [\"gemini-*\"]\n",
        );
        let h2 = host(&[(CONFIG_VAR, &cfg2.to_string_lossy())], cfg!(windows));
        assert!(!has_model_filter_in_tree(&t2.0, &h2));

        t2.write(
            "build/target/CACHEDIR.TAG",
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        );
        t2.write("build/target/tool/.hookah.toml", "");
        assert!(has_model_filter_in_tree(&t2.0, &h2));
    }

    #[test]
    fn tree_detection_requires_an_effective_user_project_restriction() {
        let t = Scratch::new();
        let child = t.0.join("child");
        let pattern = child.to_string_lossy().replace('\\', "/");
        let restriction = format!("[[project]]\npath = {pattern:?}\nmodels = []\n");
        let config = t.write("user.toml", &restriction);
        let h = host(&[(CONFIG_VAR, &config.to_string_lossy())], cfg!(windows));

        assert!(!has_model_filter_in_tree(&t.0, &h));
        fs::create_dir(&child).unwrap();
        assert!(has_model_filter_in_tree(&t.0, &h));
        fs::write(
            &config,
            format!("{restriction}[[project]]\npath = {pattern:?}\nmodels = [\"*\"]\n"),
        )
        .unwrap();
        assert!(!has_model_filter_in_tree(&t.0, &h));
    }

    #[test]
    fn tree_filter_detection_handles_nested_git_roots_and_git_root_placeholders() {
        let t = Scratch::new();
        fs::create_dir_all(t.0.join(".git")).unwrap();
        fs::create_dir_all(t.0.join("frontend")).unwrap();
        fs::create_dir_all(t.0.join("backend")).unwrap();

        // A [[project]] with `{git_root}/backend` applies once backend has its own config root.
        let cfg_placeholder = t.write(
            "user-placeholder.toml",
            "[[project]]\npath = \"{git_root}/backend\"\nmodels = [\"claude-sonnet-*\"]\n",
        );
        let h = host(
            &[("HOOKAH_CONFIG", &cfg_placeholder.to_string_lossy())],
            false,
        );
        assert!(!has_model_filter_in_tree(&t.0.join("frontend"), &h));
        assert!(!has_model_filter_in_tree(&t.0.join("backend"), &h));
        let backend_config = t.write("backend/.hookah.toml", "");
        assert!(has_model_filter_in_tree(&t.0.join("backend"), &h));
        fs::remove_file(backend_config).unwrap();

        // Unrestricted root (`models = ["*"]`) with a nested git checkout 4 levels down that
        // inherits the user's top-level `models` filter MUST be detected.
        t.write(PROJECT_FILE, "models = [\"*\"]\n");
        let nested_git = t.0.join("a/b/c/d");
        fs::create_dir_all(nested_git.join(".git")).unwrap();
        let cfg_global = t.write("user-global.toml", "models = [\"gemini-*\"]\n");
        let h_global = host(&[("HOOKAH_CONFIG", &cfg_global.to_string_lossy())], false);
        assert!(has_model_filter_in_tree(&t.0, &h_global));
    }

    #[test]
    fn multi_root_scan_distinguishes_timeout_and_interleaves_secondary_roots() {
        let wide = Scratch::new();
        for i in 0..300 {
            fs::create_dir(wide.0.join(format!("d{i:03}"))).unwrap();
        }
        let filtered = Scratch::new();
        filtered.write("nested/.hookah.toml", "models = [\"gemini-*\"]\n");
        let h = host(&[], false);

        // An already-expired deadline reports `TimedOut` rather than `None`.
        assert_eq!(
            has_model_filter_in_trees_until(
                std::slice::from_ref(&wide.0),
                &h,
                Some(Instant::now()),
            ),
            TreeFilterScan::TimedOut
        );
        // Without a deadline, the completed unrestricted scan returns `None`.
        assert_eq!(
            has_model_filter_in_trees_until(std::slice::from_ref(&wide.0), &h, None),
            TreeFilterScan::None
        );
        // Round-robin BFS finds the nested filter in the second root promptly despite a wide
        // unrestricted first root.
        assert_eq!(
            has_model_filter_in_trees_until(&[wide.0.clone(), filtered.0.clone()], &h, None),
            TreeFilterScan::Found
        );
    }
}
