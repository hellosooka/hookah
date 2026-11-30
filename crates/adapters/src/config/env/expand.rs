//! Value expansion and path matching. Pure string logic, no I/O.
//!
//! Expansion is a single pass, so substituted text is never expanded again:
//!
//! - a leading `~` (alone, or followed by `/` or `\`) is the home directory;
//! - `{root}` is the project root and `{git_root}` the root of its git checkout;
//! - `${NAME}` is the inherited environment variable `NAME` (empty when unset).
//!
//! Anything else, including an unknown `{name}` or a `$` without braces, stays as written.

/// What a value can refer to.
pub struct Context<'a> {
    /// The user's home directory.
    pub home: Option<&'a str>,
    /// The project root.
    pub root: &'a str,
    /// The root of the git checkout, or the project root when there is none.
    pub git_root: &'a str,
    /// Inherited environment lookup.
    pub var: &'a dyn Fn(&str) -> Option<String>,
}

/// Expands `value`.
pub fn expand(value: &str, ctx: &Context) -> String {
    let (home, rest) = split_home(value, ctx.home);
    let mut out = String::from(home);
    let mut rest = rest;
    while let Some(i) = rest.find(['{', '$']) {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        if let Some((text, after)) = substitute(tail, ctx) {
            out.push_str(&text);
            rest = after;
        } else {
            out.push_str(&tail[..1]);
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}

fn split_home<'a>(value: &'a str, home: Option<&'a str>) -> (&'a str, &'a str) {
    match (home, value.strip_prefix('~')) {
        (Some(home), Some(rest))
            if rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\') =>
        {
            (home, rest)
        }
        _ => ("", value),
    }
}

/// The replacement for the placeholder at the start of `tail`, and the text after it.
fn substitute<'a>(tail: &'a str, ctx: &Context) -> Option<(String, &'a str)> {
    if let Some(after) = tail.strip_prefix("{root}") {
        return Some((ctx.root.to_string(), after));
    }
    if let Some(after) = tail.strip_prefix("{git_root}") {
        return Some((ctx.git_root.to_string(), after));
    }
    let name_and_rest = tail.strip_prefix("${")?;
    let (name, after) = name_and_rest.split_once('}')?;
    if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    Some(((ctx.var)(name).unwrap_or_default(), after))
}

fn normalize(s: &str, windows: bool) -> String {
    let s = s.replace('\\', "/");
    let s = s.trim_end_matches('/').to_string();
    if windows { s.to_lowercase() } else { s }
}

/// Normalizes `s` the same way as [`matches`], borrowing without allocating when `windows` is
/// false and `s` contains no backslashes.
pub fn normalize_cow(s: &str, windows: bool) -> std::borrow::Cow<'_, str> {
    if !windows && !s.contains('\\') {
        std::borrow::Cow::Borrowed(s.trim_end_matches('/'))
    } else {
        std::borrow::Cow::Owned(normalize(s, windows))
    }
}

/// One pre-compiled non-`**` segment of a [`CompiledPattern`].
enum CompiledSeg {
    Literal(String),
    PrefixStar(String),
    SuffixStar(String),
    Wildcard(String),
}

impl CompiledSeg {
    fn new(seg: &str) -> Self {
        if !seg.contains(['*', '?']) {
            return Self::Literal(seg.to_owned());
        }
        let trimmed_end = seg.trim_end_matches('*');
        if trimmed_end.len() < seg.len() && !trimmed_end.contains(['*', '?']) {
            return Self::PrefixStar(trimmed_end.to_owned());
        }
        let trimmed_start = seg.trim_start_matches('*');
        if trimmed_start.len() < seg.len() && !trimmed_start.contains(['*', '?']) {
            return Self::SuffixStar(trimmed_start.to_owned());
        }
        Self::Wildcard(seg.to_owned())
    }

    #[inline]
    fn matches(&self, text: &str) -> bool {
        match self {
            Self::Literal(lit) => text == lit,
            Self::PrefixStar(prefix) => text.starts_with(prefix.as_str()),
            Self::SuffixStar(suffix) => text.ends_with(suffix.as_str()),
            Self::Wildcard(pat) => wildcard(pat, text),
        }
    }
}

/// A pre-normalized `[[project]]` path pattern for repeated linear-time matching during workspace
/// scans.
///
/// Splits the pattern into non-`**` segment chunks (`leading`, followed by any `middle` chunks
/// separated by `**`). Because a pattern selects any matched directory and everything below it,
/// matching a path is equivalent to matching `leading ** middle[0] ** ... ** middle[k] **`, which
/// greedy earliest-match solves in linear time without backtracking or per-call allocations.
pub struct CompiledPattern {
    leading: Vec<CompiledSeg>,
    middle: Vec<Vec<CompiledSeg>>,
    has_double_star: bool,
    min_segs: usize,
}

impl CompiledPattern {
    /// Pre-normalizes and compiles `pattern` once.
    pub fn new(pattern: &str, windows: bool) -> Self {
        let norm = normalize(pattern, windows);
        let mut leading = Vec::new();
        let mut middle = Vec::new();
        let mut has_double_star = false;
        let mut current = Vec::new();
        let mut min_segs = 0usize;
        for seg in norm.split('/') {
            if seg == "**" {
                if !has_double_star {
                    leading = std::mem::take(&mut current);
                    has_double_star = true;
                } else if !current.is_empty() {
                    middle.push(std::mem::take(&mut current));
                }
            } else {
                min_segs += 1;
                current.push(CompiledSeg::new(seg));
            }
        }
        if !has_double_star {
            leading = current;
        } else if !current.is_empty() {
            middle.push(current);
        }
        Self {
            leading,
            middle,
            has_double_star,
            min_segs,
        }
    }

    /// Whether this pattern matches the normalized, `/`-split path `path_segs`.
    pub fn matches_segs(&self, path_segs: &[&str]) -> bool {
        if path_segs.is_empty() || path_segs.len() < self.min_segs {
            return false;
        }
        if !self.has_double_star {
            return chunk_matches(&self.leading, &path_segs[..self.leading.len()]);
        }
        if let Some(last) = self.middle.last() {
            // Fast reject before checking shared workspace prefixes: the final chunk must appear
            // somewhere at or after the earliest position left by preceding chunks.
            let min_start = self.min_segs - last.len();
            let max_start = path_segs.len() - last.len();
            if !(min_start..=max_start).any(|i| chunk_matches(last, &path_segs[i..i + last.len()]))
            {
                return false;
            }
        }
        if !chunk_matches(&self.leading, &path_segs[..self.leading.len()]) {
            return false;
        }
        let mut pos = self.leading.len();
        let mut rem_min = self.min_segs - pos;
        for chunk in &self.middle {
            let len = chunk.len();
            rem_min -= len;
            let max_start = path_segs.len() - len - rem_min;
            let Some(found) =
                (pos..=max_start).find(|&i| chunk_matches(chunk, &path_segs[i..i + len]))
            else {
                return false;
            };
            pos = found + len;
        }
        true
    }

    /// Whether this pattern can match `dir_segs` itself or some descendant below it.
    pub fn may_match_tree_segs(&self, dir_segs: &[&str]) -> bool {
        if self.matches_segs(dir_segs) {
            return true;
        }
        if self.has_double_star {
            let n = self.leading.len().min(dir_segs.len());
            chunk_matches(&self.leading[..n], &dir_segs[..n])
        } else {
            self.leading.len() > dir_segs.len()
                && chunk_matches(&self.leading[..dir_segs.len()], dir_segs)
        }
    }
}

#[inline]
fn chunk_matches(chunk: &[CompiledSeg], segs: &[&str]) -> bool {
    chunk.iter().zip(segs).all(|(p, s)| p.matches(s))
}

#[inline]
fn raw_chunk_matches(chunk: &[&str], segs: &[&str]) -> bool {
    chunk.iter().zip(segs).all(|(p, s)| wildcard(p, s))
}

/// Linear-time prefix-aware glob match of `pat_segs` against already-split `path_segs`.
fn match_raw_segs(pat_segs: &[&str], path_segs: &[&str]) -> bool {
    if path_segs.is_empty() {
        return false;
    }
    let min_segs = pat_segs.iter().filter(|&&s| s != "**").count();
    if path_segs.len() < min_segs {
        return false;
    }
    let Some(first_ds) = pat_segs.iter().position(|&s| s == "**") else {
        return raw_chunk_matches(pat_segs, &path_segs[..pat_segs.len()]);
    };
    if !raw_chunk_matches(&pat_segs[..first_ds], &path_segs[..first_ds]) {
        return false;
    }
    let mut pos = first_ds;
    let mut rem_min = min_segs - first_ds;
    let mut idx = first_ds + 1;
    while idx < pat_segs.len() {
        while idx < pat_segs.len() && pat_segs[idx] == "**" {
            idx += 1;
        }
        if idx >= pat_segs.len() {
            break;
        }
        let start = idx;
        while idx < pat_segs.len() && pat_segs[idx] != "**" {
            idx += 1;
        }
        let chunk = &pat_segs[start..idx];
        let len = chunk.len();
        rem_min -= len;
        let max_start = path_segs.len() - len - rem_min;
        let Some(found) =
            (pos..=max_start).find(|&i| raw_chunk_matches(chunk, &path_segs[i..i + len]))
        else {
            return false;
        };
        pos = found + len;
    }
    true
}

/// Matches a raw `pattern` against an already-normalized, `/`-split `path_segs`.
pub fn matches_against_segs(pattern: &str, path_segs: &[&str], windows: bool) -> bool {
    let pat = normalize_cow(pattern, windows);
    let pat_segs: Vec<&str> = pat.split('/').collect();
    match_raw_segs(&pat_segs, path_segs)
}

/// Whether the project at `path` is selected by `pattern`.
///
/// A pattern without `*` or `?` is a prefix: it selects the directory and everything below it. A
/// glob selects a directory it matches and everything below that, where `*` and `?` stay inside
/// one path segment and `**` spans any number of segments. Separators are normalized, so `\` and
/// `/` are the same; `windows` also ignores case.
pub fn matches(pattern: &str, path: &str, windows: bool) -> bool {
    let (pattern, path) = (
        normalize_cow(pattern, windows),
        normalize_cow(path, windows),
    );
    let pat: Vec<&str> = pattern.split('/').collect();
    let current: Vec<&str> = path.split('/').collect();
    match_raw_segs(&pat, &current)
}

/// Whether `pattern` can match `dir` itself or some descendant path below `dir`.
///
/// Uses the same separator normalization, case sensitivity, and glob semantics as [`matches`].
pub fn may_match_tree(pattern: &str, dir: &str, windows: bool) -> bool {
    let (pattern, dir) = (normalize_cow(pattern, windows), normalize_cow(dir, windows));
    let pat: Vec<&str> = pattern.split('/').collect();
    let dir_segs: Vec<&str> = dir.split('/').collect();
    if match_raw_segs(&pat, &dir_segs) {
        return true;
    }
    if let Some(first_ds) = pat.iter().position(|&s| s == "**") {
        let n = first_ds.min(dir_segs.len());
        raw_chunk_matches(&pat[..n], &dir_segs[..n])
    } else {
        pat.len() > dir_segs.len() && raw_chunk_matches(&pat[..dir_segs.len()], &dir_segs)
    }
}

/// `*` (any run) and `?` (any one character) inside a single segment, iterative and allocation-free.
fn wildcard(pat: &str, text: &str) -> bool {
    if !pat.contains(['*', '?']) {
        return pat == text;
    }
    let mut p = pat;
    let mut t = text;
    let mut star: Option<(&str, &str)> = None;
    loop {
        if let Some(rest) = p.strip_prefix('*') {
            let rest = rest.trim_start_matches('*');
            p = rest;
            star = Some((rest, t));
            continue;
        }
        let mut pc = p.chars();
        let mut tc = t.chars();
        match (pc.next(), tc.next()) {
            (None, None) => return true,
            (Some(a), Some(b)) if a == '?' || a == b => {
                p = pc.as_str();
                t = tc.as_str();
            }
            _ => {
                let Some((sp, st)) = star else {
                    return false;
                };
                let mut stc = st.chars();
                if stc.next().is_none() {
                    return false;
                }
                let next_st = stc.as_str();
                p = sp;
                t = next_st;
                star = Some((sp, next_st));
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn run(value: &str) -> String {
        let var = |n: &str| match n {
            "PATH" => Some("/bin:/usr/bin".to_string()),
            "EMPTY" => Some(String::new()),
            _ => None,
        };
        let ctx = Context {
            home: Some("/home/u"),
            root: "/p/app",
            git_root: "/p",
            var: &var,
        };
        expand(value, &ctx)
    }

    #[test]
    fn expands_home_only_at_the_start() {
        assert_eq!(run("~"), "/home/u");
        assert_eq!(run("~/x"), "/home/u/x");
        assert_eq!(run("~\\x"), "/home/u\\x");
        assert_eq!(run("-s ~/x"), "-s ~/x");
        assert_eq!(run("~other/x"), "~other/x");
    }

    #[test]
    fn expands_without_home_leaves_the_tilde() {
        let var = |_: &str| None;
        let ctx = Context {
            home: None,
            root: "/r",
            git_root: "/r",
            var: &var,
        };
        assert_eq!(expand("~/x", &ctx), "~/x");
    }

    #[test]
    fn expands_placeholders() {
        assert_eq!(run("{root}/bin:${PATH}"), "/p/app/bin:/bin:/usr/bin");
        assert_eq!(run("-s {git_root}/s.xml"), "-s /p/s.xml");
        assert_eq!(run("a${EMPTY}b${NOPE}c"), "abc");
    }

    #[test]
    fn leaves_what_it_does_not_know() {
        assert_eq!(
            run("{other} $HOME ${ ${} ${PATH"),
            "{other} $HOME ${ ${} ${PATH"
        );
        assert_eq!(run("{root"), "{root");
        assert_eq!(run(""), "");
    }

    #[test]
    fn substituted_text_is_not_expanded_again() {
        let var = |n: &str| (n == "A").then(|| "${B}".to_string());
        let ctx = Context {
            home: None,
            root: "{git_root}",
            git_root: "g",
            var: &var,
        };
        assert_eq!(expand("${A}{root}", &ctx), "${B}{git_root}");
    }

    #[test]
    fn a_plain_pattern_is_a_prefix() {
        assert!(matches("/w/corp", "/w/corp", false));
        assert!(matches("/w/corp", "/w/corp/app/sub", false));
        assert!(matches("/w/corp/", "/w/corp/app", false));
        assert!(!matches("/w/corp", "/w/corporate", false));
        assert!(!matches("/w/corp", "/w", false));
    }

    #[test]
    fn globs_span_segments_with_double_star() {
        assert!(matches("/w/corp/**", "/w/corp/a/b", false));
        assert!(matches("/w/corp/**", "/w/corp", false));
        assert!(!matches("/w/corp/**", "/w/other/a", false));
        assert!(matches("/w/**/app", "/w/a/b/app", false));
        assert!(matches("/w/**/app", "/w/app/sub", false));
        assert!(!matches("/w/**/app", "/w/a/b/api", false));
    }

    #[test]
    fn single_star_stays_in_a_segment_but_covers_what_is_below() {
        assert!(matches("/w/*", "/w/a", false));
        assert!(matches("/w/*", "/w/a/b", false));
        assert!(!matches("/w/*", "/w", false));
        assert!(matches("/w/c*p/x", "/w/corp/x", false));
        assert!(matches("/w/c?rp", "/w/corp", false));
        assert!(!matches("/w/c?rp", "/w/coorp", false));
        assert!(matches("/w/*r*", "/w/corp", false));
        assert!(!matches("/w/a*b", "/w/axc", false));
        assert!(matches("/w/a*b*c", "/w/aXbYbZc", false));
    }

    #[test]
    fn windows_paths_and_case() {
        assert!(matches("C:\\Work\\corp\\**", "C:\\Work\\corp\\app", true));
        assert!(matches("c:/work/corp", "C:\\Work\\Corp\\app", true));
        assert!(!matches("c:/work/corp", "C:\\Work\\Corp\\app", false));
        assert!(!matches("C:/Work/corp", "D:/Work/corp", true));
    }

    #[test]
    fn may_match_tree_normalizes_separators_and_checks_descendants() {
        assert!(may_match_tree("/w/bin", "/w/bin", false));
        assert!(may_match_tree("/w\\bin", "/w/bin", false));
        assert!(may_match_tree("/w\\bin/", "/w/bin", false));
        assert!(may_match_tree("/w/bin", "/w/bin/tool", false));
        assert!(may_match_tree("/w\\bin\\tool", "/w/bin", false));
        assert!(!may_match_tree("/w/bin", "/w/binary", false));
        assert!(!may_match_tree("/w/bin", "/w/node_modules", false));

        assert!(may_match_tree("/w/*/tool", "/w/bin", false));
        assert!(may_match_tree("/w/b*/tool", "/w/bin", false));
        assert!(!may_match_tree("/w/c*/tool", "/w/bin", false));
        assert!(may_match_tree("/w/**/tool", "/w/bin", false));
        assert!(!may_match_tree("/other/**/tool", "/w/bin", false));
        assert!(may_match_tree("C:\\Work\\Bin\\Tool", "c:/work/bin", true));
        assert!(!may_match_tree("C:\\Work\\Bin\\Tool", "c:/work/bin", false));
    }

    #[test]
    fn compiled_pattern_agrees_with_matches_and_may_match_tree() {
        let cases = [
            ("/w/bin", "/w/bin", false),
            ("/w\\bin", "/w/bin/tool", false),
            ("/w/bin", "/w/binary", false),
            ("/w/**/service7", "/w/a/b/service7", false),
            ("/w/**/service7", "/w/a/b/service7/sub", false),
            ("/w/**/service7", "/w/a/b/other", false),
            ("/w/**/absent0-*", "/w/src/a/b/absent0-api", false),
            ("/w/**/absent0-*", "/w/src/a/b/absent1-api", false),
            (
                "/w/src/**/group*/**/service0-*",
                "/w/src/a/group12/b/service0-web/sub",
                false,
            ),
            (
                "/w/src/**/group*/**/service0-*",
                "/w/src/a/group12/b/dir45",
                false,
            ),
            (
                "**/packages/**/service*-app",
                "/x/packages/y/service1-app",
                false,
            ),
            ("**/packages/**/*-svc", "/x/packages/y/auth-svc", false),
            ("**/packages/**/*-svc", "/x/packages/y/auth-api", false),
            ("**", "/any/path", false),
            ("/**", "/", false),
            ("/w/**/**/**/app", "/w/a/b/app/sub", false),
            ("/w/c?rp", "/w/cörp", false),
            ("/w/*/tool", "/w/bin", false),
            ("/w/c*/tool", "/w/bin", false),
            ("C:\\Work\\**\\App", "c:/work/a/app", true),
            ("C:\\Work\\**\\App", "c:/work/a/app", false),
        ];
        for (pat, path, windows) in cases {
            let compiled = CompiledPattern::new(pat, windows);
            let norm = normalize_cow(path, windows);
            let segs: Vec<&str> = norm.split('/').collect();
            assert_eq!(
                compiled.matches_segs(&segs),
                matches(pat, path, windows),
                "matches {pat} vs {path}"
            );
            assert_eq!(
                matches_against_segs(pat, &segs, windows),
                matches(pat, path, windows),
                "matches_against_segs {pat} vs {path}"
            );
            assert_eq!(
                compiled.may_match_tree_segs(&segs),
                may_match_tree(pat, path, windows),
                "may_match_tree {pat} vs {path}"
            );
        }
    }
}
