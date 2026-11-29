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

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use hookah_domain::model::ModelFilter;

pub use runner::ProjectEnvRunner;

use expand::{Context, expand, matches, may_match_tree};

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

/// True when `HOOKAH_MODELS` is explicitly set in the environment to allow all models (e.g. `"*"`),
/// overriding every config file across the entire workspace.
pub fn models_env_allows_all(host: &Host) -> bool {
    let Some(raw) = (host.var)(MODELS_VAR) else {
        return false;
    };
    let parts: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    !parts.is_empty() && ModelFilter::from_patterns(parts).is_all()
}

/// True if `dir` itself, a matching `[[project]]` section of the user config, `HOOKAH_MODELS`, or
/// any nested `.hookah.toml` / `.hookah.local.toml` below `dir` currently restricts models (i.e.
/// resolves to something other than [`ModelFilter::All`]).
///
/// When `HOOKAH_MODELS` is set in the environment it overrides every config file, so
/// `HOOKAH_MODELS="*"` immediately returns `false` without walking the tree.
pub fn has_model_filter_in_tree(dir: &Path, host: &Host) -> bool {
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
    let dir = dunce::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let resolved = resolve(&dir, host);
    if !resolved.models.filter.is_all() {
        return true;
    }
    let user_parsed = resolved
        .user_config
        .as_deref()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|content| file::parse(&content).ok());
    let mut check_unmarked = false;
    let mut unpruned = Unpruned::default();
    let home = host.home();
    if let Some(parsed) = user_parsed {
        let user_text = resolved.user_config.as_deref().map(text);
        let (root_text, git_text) = (text(&resolved.root), text(&resolved.git_root));
        let ctx = Context {
            home: home.as_deref(),
            root: &root_text,
            git_root: &git_text,
            var: &*host.var,
        };
        let top_restricted = parsed
            .models
            .as_ref()
            .is_some_and(|list| !ModelFilter::from_patterns(list.iter().cloned()).is_all());
        let any_dynamic = parsed
            .project
            .iter()
            .any(|s| s.path.contains("{root}") || s.path.contains("{git_root}"));
        let mut any_section_restricted = false;
        for section in &parsed.project {
            let restricted = section
                .models
                .as_ref()
                .is_some_and(|list| !ModelFilter::from_patterns(list.iter().cloned()).is_all());
            if !restricted {
                continue;
            }
            any_section_restricted = true;
            if section.path.contains("{root}") || section.path.contains("{git_root}") {
                // Dynamic `{root}` / `{git_root}` rules are expanded against each directory's
                // effective roots during the walk, and when exploring inside an otherwise skipped
                // directory only matches whose effective source is one of these rules count.
                unpruned.dynamic_patterns.push(section.path.clone());
                if let Some(user_text) = &user_text {
                    unpruned
                        .dynamic_sources
                        .push(format!("{user_text} [[project]] path = {:?}", section.path));
                }
                continue;
            }
            let expanded = expand(&section.path, &ctx);
            // If a static pattern already matched `resolved.root` and `resolved` stayed `All`, a
            // later static section matching `resolved.root` (and thus every descendant) overrode it.
            let already_overridden_at_root =
                !any_dynamic && matches(&expanded, &root_text, host.windows);
            if !already_overridden_at_root {
                unpruned.static_patterns.push(expanded);
            }
        }
        // Without an enclosing config or Git root, unmarked directories can match user project
        // rules under their own paths. Once a root is established, only a new root can change the
        // filter.
        check_unmarked = resolved.root == dir && (top_restricted || any_section_restricted);
    }
    let scan = ScanContext {
        host,
        home: home.as_deref(),
        unpruned: &unpruned,
    };
    scan_nested_model_filter(
        &dir,
        &resolved.root,
        &resolved.git_root,
        check_unmarked,
        &scan,
    )
}

#[derive(Default)]
struct Unpruned {
    static_patterns: Vec<String>,
    dynamic_patterns: Vec<String>,
    dynamic_sources: Vec<String>,
}

impl Unpruned {
    fn allows(
        &self,
        sub: &Path,
        root: &Path,
        git_root: &Path,
        home: Option<&str>,
        host: &Host,
    ) -> bool {
        if self.static_patterns.is_empty() && self.dynamic_patterns.is_empty() {
            return false;
        }
        let sub_text = text(sub);
        if self
            .static_patterns
            .iter()
            .any(|p| may_match_tree(p, &sub_text, host.windows))
        {
            return true;
        }
        if self.dynamic_patterns.is_empty() {
            return false;
        }
        let (root_text, git_text) = (text(root), text(git_root));
        let ctx = Context {
            home,
            root: &root_text,
            git_root: &git_text,
            var: &*host.var,
        };
        self.dynamic_patterns
            .iter()
            .any(|raw| may_match_tree(&expand(raw, &ctx), &sub_text, host.windows))
    }

    fn matches_dynamic_source(&self, source: Option<&str>) -> bool {
        source.is_some_and(|s| self.dynamic_sources.iter().any(|ds| ds == s))
    }
}

struct ScanContext<'a> {
    host: &'a Host,
    home: Option<&'a str>,
    unpruned: &'a Unpruned,
}

const SKIP_SCAN_DIRS: &[&str] = &[
    ".hg",
    ".svn",
    "node_modules",
    "target",
    "dist",
    "build",
    ".venv",
    "venv",
    "__pycache__",
    ".tox",
    ".next",
    ".nuxt",
    "vendor",
    ".idea",
    ".vscode",
    ".gradle",
    ".mvn",
    "out",
    "obj",
];

fn has_root_marker(dir: &Path) -> bool {
    dir.join(PROJECT_FILE).is_file() || dir.join(LOCAL_FILE).is_file() || dir.join(".git").exists()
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

fn is_skipped_dir(parent: &Path, entry_path: &Path, name: &str, windows: bool) -> bool {
    if SKIP_SCAN_DIRS.contains(&name) {
        return true;
    }
    let Some(canonical) = SKIP_SCAN_DIRS.iter().find(|s| s.eq_ignore_ascii_case(name)) else {
        return false;
    };
    windows || same_path_entry(entry_path, &parent.join(canonical))
}

fn scan_nested_model_filter(
    start: &Path,
    initial_root: &Path,
    initial_git_root: &Path,
    check_unmarked: bool,
    scan: &ScanContext<'_>,
) -> bool {
    let mut stack = vec![(
        start.to_path_buf(),
        0usize,
        check_unmarked,
        initial_root.to_path_buf(),
        initial_git_root.to_path_buf(),
        false,
    )];
    while let Some((dir, depth, check_unmarked, cur_root, cur_git_root, dynamic_only)) = stack.pop()
    {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut child_dirs: Vec<(PathBuf, Option<String>)> = Vec::new();
        let mut marks_config = false;
        let mut marks_git = false;
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                if !kind.is_symlink() && kind.is_dir() {
                    child_dirs.push((entry.path(), None));
                }
                continue;
            };
            if name_str == PROJECT_FILE || name_str == LOCAL_FILE {
                marks_config |= kind.is_file() || (kind.is_symlink() && entry.path().is_file());
                continue;
            }
            let entry_path = entry.path();
            if name_str.eq_ignore_ascii_case(PROJECT_FILE) {
                let canonical = dir.join(PROJECT_FILE);
                if same_path_entry(&entry_path, &canonical) && canonical.is_file() {
                    marks_config = true;
                    continue;
                }
            } else if name_str.eq_ignore_ascii_case(LOCAL_FILE) {
                let canonical = dir.join(LOCAL_FILE);
                if same_path_entry(&entry_path, &canonical) && canonical.is_file() {
                    marks_config = true;
                    continue;
                }
            } else if name_str == ".git" {
                marks_git |= !kind.is_symlink() || entry_path.exists();
                continue;
            } else if name_str.eq_ignore_ascii_case(".git") {
                let canonical = dir.join(".git");
                if same_path_entry(&entry_path, &canonical)
                    && (!kind.is_symlink() || canonical.exists())
                {
                    marks_git = true;
                    continue;
                }
            }
            if !kind.is_symlink() && kind.is_dir() {
                child_dirs.push((entry_path, Some(name_str.to_owned())));
            }
        }
        let marks_root = marks_config || marks_git;
        if depth > 0 && (marks_root || check_unmarked) {
            let env = resolve(&dir, scan.host);
            if !env.models.filter.is_all()
                && (!dynamic_only
                    || scan
                        .unpruned
                        .matches_dynamic_source(env.models.source.as_deref()))
            {
                return true;
            }
        }
        let next_git_root = if marks_git { dir.clone() } else { cur_git_root };
        let next_root = if marks_root { dir.clone() } else { cur_root };
        let child_check = check_unmarked && !marks_root;
        let mut normal_subdirs = Vec::new();
        let mut skipped_subdirs = Vec::new();
        let mut dynamic_subdirs = Vec::new();
        for (path, name_opt) in child_dirs {
            let skipped = name_opt
                .as_deref()
                .is_some_and(|n| is_skipped_dir(&dir, &path, n, scan.host.windows));
            if !skipped {
                normal_subdirs.push((path, dynamic_only));
            } else if !dynamic_only
                && (scan
                    .unpruned
                    .allows(&path, &next_root, &next_git_root, scan.home, scan.host)
                    || has_root_marker(&path))
            {
                skipped_subdirs.push((path, false));
            } else if !scan.unpruned.dynamic_sources.is_empty() {
                dynamic_subdirs.push((path, true));
            }
        }
        // Visit normal directories first, then explicitly unpruned skipped directories, and only
        // fall back to probing skipped subtrees for dynamic `{root}` / `{git_root}` rules last.
        for (sub, sub_dynamic_only) in dynamic_subdirs
            .into_iter()
            .rev()
            .chain(skipped_subdirs.into_iter().rev())
            .chain(normal_subdirs.into_iter().rev())
        {
            stack.push((
                sub,
                depth + 1,
                child_check,
                next_root.clone(),
                next_git_root.clone(),
                sub_dynamic_only,
            ));
        }
    }
    false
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
    fn nested_git_checkouts_and_bin_projects_detect_direct_and_inherited_filters() {
        // Direct filter under `bin/tool/.hookah.toml` without `bin/.git` or user config.
        let bin_only = Scratch::new();
        bin_only.write("bin/tool/.hookah.toml", "models = [\"gemini-*\"]\n");
        assert!(has_model_filter_in_tree(&bin_only.0, &host(&[], false)));

        // Direct and inherited filters under nested Git checkouts named `bin` or a skipped name
        // like `build`.
        for nested in ["bin", "build"] {
            let direct = Scratch::new();
            fs::create_dir_all(direct.0.join(nested).join(".git")).unwrap();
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
        fs::create_dir_all(t.0.join("node_modules/dep/.git")).unwrap();
        t.write("node_modules/dep/.hookah.toml", "models = [\"gemini-*\"]\n");
        let tools_rule = "[[project]]\npath = \"{git_root}/tools\"\nmodels = [\"gemini-*\"]\n";
        let cfg = t.write("user.toml", tools_rule);
        let h = host(&[(CONFIG_VAR, &cfg.to_string_lossy())], cfg!(windows));
        assert!(!has_model_filter_in_tree(&t.0, &h));

        // A nested checkout deeper inside a skipped directory (`build/sdk/.git`) IS found when
        // `{git_root}/tools` actually matches `build/sdk/tools`, while a later `"*"` override
        // clears it.
        fs::create_dir_all(t.0.join("build/sdk/.git")).unwrap();
        t.write("build/sdk/tools/.hookah.toml", "");
        assert!(has_model_filter_in_tree(&t.0, &h));
        let sdk_tools =
            t.0.join("build/sdk/tools")
                .to_string_lossy()
                .replace('\\', "/");
        fs::write(
            &cfg,
            format!("{tools_rule}[[project]]\npath = {sdk_tools:?}\nmodels = [\"*\"]\n"),
        )
        .unwrap();
        assert!(!has_model_filter_in_tree(&t.0, &h));

        // A dynamic rule targeting a skipped directory under a nested Git checkout still finds it
        // without unpruning unrelated `node_modules`.
        let t2 = Scratch::new();
        fs::create_dir(t2.0.join(".git")).unwrap();
        fs::create_dir_all(t2.0.join("build/.git")).unwrap();
        t2.write(
            "build/node_modules/dep/.hookah.toml",
            "models = [\"gemini-*\"]\n",
        );
        let cfg2 = t2.write(
            "user.toml",
            "[[project]]\npath = \"{git_root}/out\"\nmodels = [\"gemini-*\"]\n",
        );
        let h2 = host(&[(CONFIG_VAR, &cfg2.to_string_lossy())], cfg!(windows));
        assert!(!has_model_filter_in_tree(&t2.0, &h2));

        t2.write("build/out/tool/.hookah.toml", "");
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
}
