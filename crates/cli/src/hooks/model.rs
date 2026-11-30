//! Model gate for hook invocations.
//!
//! Resolves the effective [`ModelFilter`] per target directory and caches both directory configs
//! and the active model for the duration of a single hook invocation.
//!
//! - When a directory has no model restriction (`ModelFilter::All`), `allows` returns `true`
//!   without reading the transcript or session-model cache.
//! - When a directory explicitly disables hooks (`models = []`), `allows` returns `false` without
//!   reading the transcript or session-model cache.
//! - Otherwise the active model is resolved lazily once per hook invocation (direct `model` field,
//!   else session-model / transcript fallback) and reused across every file or nested project.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use hookah_adapters::config::env::{
    Host, TreeFilterScan, has_global_model_filter, has_model_filter_in_trees_until, resolve,
};
use hookah_adapters::store::session_model;
use hookah_application::EditRequest;
use hookah_domain::model::ModelFilter;
use hookah_harness::protocol::{Invocation, ModelHint, canonical_dir};

/// Where a hook's active model identifier came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ModelSource {
    /// Directly reported in the hook payload.
    Payload,
    /// Cached from an earlier session event (`SessionStart`, `PostModelSwitch`, `PreInvocation`).
    SessionCache,
    /// Read from the latest real model entry in the session transcript JSONL file.
    Transcript(PathBuf),
}

/// Cached per-invocation model evaluator.
pub(crate) struct ModelGate<'a> {
    harness: &'a str,
    hint: &'a ModelHint,
    host: Host,
    arrival_ns: u128,
    filters: RefCell<HashMap<PathBuf, (ModelFilter, Vec<String>)>>,
    resolved_model: RefCell<Option<Option<String>>>,
    warned: RefCell<HashSet<String>>,
    any_allowed: Cell<bool>,
    any_restricted: Cell<bool>,
    warn_stderr: bool,
}

impl<'a> ModelGate<'a> {
    /// Builds a gate backed by the current process environment.
    pub(crate) fn new(harness: &'a str, hint: &'a ModelHint) -> Self {
        Self::with_host(harness, hint, Host::from_process(), true)
    }

    /// Builds a gate with an explicit event-arrival timestamp.
    pub(crate) fn with_arrival(harness: &'a str, hint: &'a ModelHint, arrival_ns: u128) -> Self {
        Self {
            arrival_ns,
            ..Self::with_host(harness, hint, Host::from_process(), true)
        }
    }

    fn with_host(harness: &'a str, hint: &'a ModelHint, host: Host, warn_stderr: bool) -> Self {
        Self {
            harness,
            hint,
            host,
            arrival_ns: session_model::now_ns(),
            filters: RefCell::new(HashMap::new()),
            resolved_model: RefCell::new(None),
            warned: RefCell::new(HashSet::new()),
            any_allowed: Cell::new(false),
            any_restricted: Cell::new(false),
            warn_stderr,
        }
    }

    /// True if at least one `allows` check on this gate returned `true`.
    pub(crate) fn any_allowed(&self) -> bool {
        self.any_allowed.get()
    }

    /// Resolves and caches the filter for `dir`, marking this gate restricted when `models` is
    /// restricted without emitting warnings or resolving a transcript.
    pub(crate) fn probe_restricted(&self, dir: &Path) -> bool {
        let (filter, _) = self.filter_for(dir);
        if !filter.is_all() {
            self.any_restricted.set(true);
            true
        } else {
            false
        }
    }

    /// Scans `roots` for an effective model restriction, bounded by an optional `deadline`.
    pub(crate) fn workspaces_have_filter_until(
        &self,
        roots: &[PathBuf],
        deadline: Option<Instant>,
    ) -> TreeFilterScan {
        if self.any_restricted.get() {
            TreeFilterScan::Found
        } else {
            has_model_filter_in_trees_until(roots, &self.host, deadline)
        }
    }

    /// True if at least one `allows` check on this gate encountered a restricted model filter.
    pub(crate) fn any_restricted(&self) -> bool {
        self.any_restricted.get()
    }

    /// True when global configuration (`HOOKAH_MODELS` or user config) defines a model restriction.
    pub(crate) fn has_global_filter(&self) -> bool {
        self.any_restricted.get() || has_global_model_filter(&self.host)
    }

    /// Whether a hook event targeting `dir` should run for the active model.
    pub(crate) fn allows(&self, dir: &Path) -> bool {
        let (filter, warnings) = self.filter_for(dir);
        if filter.is_all() {
            self.any_allowed.set(true);
            return true;
        }
        self.any_restricted.set(true);
        if filter.is_empty() {
            self.emit_warnings(&warnings);
            return false;
        }
        let model = self.active_model();
        let allowed = filter.allows(model.as_deref());
        if allowed {
            self.any_allowed.set(true);
        } else {
            self.emit_warnings(&warnings);
        }
        allowed
    }

    fn filter_for(&self, dir: &Path) -> (ModelFilter, Vec<String>) {
        if let Some(cached) = self.filters.borrow().get(dir) {
            return cached.clone();
        }
        let found = resolve(dir, &self.host);
        let entry = (found.models.filter, found.warnings);
        self.filters
            .borrow_mut()
            .insert(dir.to_path_buf(), entry.clone());
        entry
    }

    fn active_model(&self) -> Option<String> {
        if let Some(cached) = self.resolved_model.borrow().as_ref() {
            return cached.clone();
        }
        let model = resolve_model_with_source(self.harness, self.hint).map(|(model, _)| model);
        *self.resolved_model.borrow_mut() = Some(model.clone());
        model
    }

    fn emit_warnings(&self, warnings: &[String]) {
        if !self.warn_stderr {
            return;
        }
        let mut seen = self.warned.borrow_mut();
        for w in warnings {
            if seen.insert(w.clone()) {
                let _ = writeln!(std::io::stderr(), "hookah: warning: config: {w}");
            }
        }
    }
}

/// Persists the session's active model when a main-session `SessionStart` or `PostModelSwitch`
/// event carries one and a model filter is currently active, and refreshes any already-cached
/// session record whenever any main-session event reports a direct model (including mid-session
/// edits whose checks were skipped and temporary `HOOKAH_MODELS="*"` overrides).
///
/// Creates no session cache file when `models` is unset (or overridden to `"*"`) across every
/// mounted workspace root.
pub(crate) fn record_session_model(
    harness: &str,
    invocation: &Invocation,
    hint: &ModelHint,
    gate: &ModelGate<'_>,
) {
    if hint.is_subagent {
        return;
    }
    let Some(model) = hint.model.as_deref() else {
        return;
    };
    let Some(session) = hint.session.as_deref() else {
        return;
    };
    let is_start = matches!(invocation, Invocation::Start(_));
    let should_update_existing = session_model::exists(harness, session);
    let should_record = if should_update_existing {
        true
    } else if !is_start && !hint.model_switch {
        false
    } else {
        let mut dirs = Vec::new();
        let mut push_dir = |dir: &Path| {
            let canonical = canonical_dir(dir);
            if !dirs.contains(&canonical) {
                dirs.push(canonical);
            }
        };
        if let Invocation::Start(req) = invocation {
            push_dir(&req.cwd);
        }
        if let Some(cwd) = hint.cwd.as_deref() {
            push_dir(cwd);
        }
        for root in &hint.roots {
            push_dir(root);
        }
        if dirs.is_empty() {
            gate.has_global_filter()
        } else {
            matches!(
                gate.workspaces_have_filter_until(&dirs, None),
                TreeFilterScan::Found
            )
        }
    };
    if should_record {
        let from_switch = hint.model_switch || (!is_start && should_update_existing);
        session_model::record_at(
            harness,
            session,
            model,
            gate.arrival_ns,
            from_switch,
            hint.transcript.as_deref(),
        );
    }
}

/// Refreshes an already-cached Antigravity session model when an edit event carries a direct
/// `modelName`, without scanning the workspace or creating a new cache file.
pub(crate) fn refresh_antigravity_model(hint: &ModelHint, arrival_ns: u128) {
    let Some(model) = hint.model.as_deref() else {
        return;
    };
    let Some(session) = hint.session.as_deref() else {
        return;
    };
    if session_model::exists("antigravity", session) {
        session_model::record_at(
            "antigravity",
            session,
            model,
            arrival_ns,
            true,
            hint.transcript.as_deref(),
        );
    }
}

/// Records Antigravity's reported `modelName` only if no session-model file exists yet and
/// `gate` observed a restricted scope during this invocation, so a slower event can never
/// overwrite a newer model written concurrently.
pub(crate) fn record_antigravity_model_if_absent(
    hint: &ModelHint,
    gate: &ModelGate<'_>,
    is_update: bool,
) {
    if !gate.any_restricted() {
        return;
    }
    let Some(model) = hint.model.as_deref() else {
        return;
    };
    let Some(session) = hint.session.as_deref() else {
        return;
    };
    session_model::record_if_absent(
        "antigravity",
        session,
        model,
        gate.arrival_ns,
        is_update,
        hint.transcript.as_deref(),
    );
}

/// Persists Antigravity's reported `modelName` for the conversation when a model restriction is
/// found in a mounted workspace or its nested projects, or when updating an existing session
/// record so temporary `HOOKAH_MODELS="*"` overrides cannot leave a stale model behind.
///
/// Bounding workspace discovery by `deadline` prevents oversized workspaces from exceeding
/// Antigravity's hook timeout. Returns `true` when a record was written.
pub(crate) fn record_antigravity_model_until(
    roots: &[PathBuf],
    hint: &ModelHint,
    gate: &ModelGate<'_>,
    is_update: bool,
    deadline: Option<Instant>,
) -> bool {
    if roots.is_empty() {
        return false;
    }
    let Some(model) = hint.model.as_deref() else {
        return false;
    };
    let Some(session) = hint.session.as_deref() else {
        return false;
    };
    let should_update_existing = session_model::exists("antigravity", session);
    if should_update_existing
        || matches!(
            gate.workspaces_have_filter_until(roots, deadline),
            TreeFilterScan::Found | TreeFilterScan::TimedOut
        )
    {
        session_model::record_at(
            "antigravity",
            session,
            model,
            gate.arrival_ns,
            is_update,
            hint.transcript.as_deref(),
        );
        return true;
    }
    false
}

/// The directory whose config governs `request`.
pub(crate) fn edit_dir(request: &EditRequest) -> &Path {
    request.file.parent().unwrap_or(&request.display_root)
}

/// Filters file-level edit invocations through `gate`.
///
/// `Start` and `Stop` are not gated here because they discover nested projects below `cwd`/`root`
/// and apply `gate` per discovered project inside `StartSession` and `CheckSession`.
pub(crate) fn filter_edits(invocation: Invocation, gate: &ModelGate<'_>) -> Invocation {
    match invocation {
        Invocation::Edit(req) => {
            if gate.allows(edit_dir(&req)) {
                Invocation::Edit(req)
            } else {
                Invocation::Ignore
            }
        }
        Invocation::EditBatch(reqs) => {
            let kept: Vec<_> = reqs
                .into_iter()
                .filter(|r| gate.allows(edit_dir(r)))
                .collect();
            if kept.is_empty() {
                Invocation::Ignore
            } else {
                Invocation::EditBatch(kept)
            }
        }
        other => other,
    }
}

/// Resolves the active model for `hint` together with the source that supplied it.
///
/// Purely read-only: creates no cache directories.
pub(crate) fn resolve_model_with_source(
    harness: &str,
    hint: &ModelHint,
) -> Option<(String, ModelSource)> {
    if let Some(model) = hint.model.clone() {
        return Some((model, ModelSource::Payload));
    }
    let resolved = session_model::resolve_with_origin(
        harness,
        hint.session.as_deref(),
        hint.transcript.as_deref(),
        !hint.is_subagent,
    )?;
    let source = match resolved.origin {
        session_model::ModelOrigin::SessionCache => ModelSource::SessionCache,
        session_model::ModelOrigin::Transcript => {
            ModelSource::Transcript(hint.transcript.clone().unwrap_or_default())
        }
    };
    Some((resolved.model, source))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn scratch(name: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "hookah-model-gate-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        canonical_dir(&dir)
    }

    fn quiet_host() -> Host {
        Host {
            var: Box::new(|_| None),
            windows: false,
        }
    }

    #[test]
    fn allows_everything_by_default_and_filters_when_configured() {
        let dir = scratch("basic");
        let file = dir.join("src/lib.rs");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let req = EditRequest::new(&file, &dir);

        let empty_hint = ModelHint::default();
        let gate = ModelGate::with_host("claude", &empty_hint, quiet_host(), false);
        assert_eq!(
            filter_edits(Invocation::Edit(req.clone()), &gate),
            Invocation::Edit(req.clone())
        );

        fs::write(dir.join(".hookah.toml"), "models = [\"claude-sonnet-*\"]\n").unwrap();
        let yes = ModelHint {
            model: Some("claude-sonnet-4-6".into()),
            ..ModelHint::default()
        };
        let no = ModelHint {
            model: Some("claude-opus-4-6".into()),
            ..ModelHint::default()
        };
        let yes_gate = ModelGate::with_host("claude", &yes, quiet_host(), false);
        assert_eq!(
            filter_edits(Invocation::Edit(req.clone()), &yes_gate),
            Invocation::Edit(req.clone())
        );
        let no_gate = ModelGate::with_host("claude", &no, quiet_host(), false);
        assert_eq!(
            filter_edits(Invocation::Edit(req.clone()), &no_gate),
            Invocation::Ignore
        );
        let unknown_gate = ModelGate::with_host("claude", &empty_hint, quiet_host(), false);
        assert_eq!(
            filter_edits(Invocation::Edit(req), &unknown_gate),
            Invocation::Ignore
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn falls_back_to_transcript_once_and_skips_it_for_empty_filter() {
        let dir = scratch("transcript");
        fs::write(dir.join(".hookah.toml"), "models = []\n").unwrap();
        let transcript = dir.join("session.jsonl");
        fs::write(
            &transcript,
            r#"{"type":"assistant","message":{"model":"claude-opus-4-6","content":[]}}"#,
        )
        .unwrap();
        let hint = ModelHint {
            transcript: Some(transcript.clone()),
            ..ModelHint::default()
        };

        // Empty filter short-circuits before touching the transcript.
        let empty_gate = ModelGate::with_host("claude", &hint, quiet_host(), false);
        assert!(!empty_gate.allows(&dir));
        assert!(empty_gate.resolved_model.borrow().is_none());

        // Restrictive filter resolves the transcript once and caches it for later files.
        fs::write(dir.join(".hookah.toml"), "models = [\"claude-opus-*\"]\n").unwrap();
        let gate = ModelGate::with_host("claude", &hint, quiet_host(), false);
        assert!(gate.allows(&dir));
        let _ = fs::remove_file(&transcript);
        assert!(
            gate.allows(&dir),
            "reuses cached model instead of rereading"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn edit_batch_filters_each_file_against_its_own_project_config() {
        let dir = scratch("batch");
        let a = dir.join("a");
        let b = dir.join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join(".hookah.toml"), "models = [\"gpt-5*\"]\n").unwrap();
        fs::write(b.join(".hookah.toml"), "models = [\"claude-*\"]\n").unwrap();

        let req_a = EditRequest::new(a.join("x.rs"), &dir);
        let req_b = EditRequest::new(b.join("y.rs"), &dir);
        let hint = ModelHint {
            model: Some("gpt-5.3-codex".into()),
            ..ModelHint::default()
        };
        let gate = ModelGate::with_host("opencode", &hint, quiet_host(), false);
        let filtered = filter_edits(Invocation::EditBatch(vec![req_a.clone(), req_b]), &gate);
        assert_eq!(filtered, Invocation::EditBatch(vec![req_a]));
        let _ = fs::remove_dir_all(dir);
    }
}
