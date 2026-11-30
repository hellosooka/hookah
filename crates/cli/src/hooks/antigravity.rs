//! Wire Antigravity's hook events and its per-conversation feedback to the use cases.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use hookah_adapters::store::hook_feedback::HookFeedback;
use hookah_adapters::store::session_model;
use hookah_application::{StartRequest, StopRequest};
use hookah_harness::antigravity::{self, Event};
use hookah_harness::protocol::{Invocation, Response, blocking_report, merge_outcomes};

use crate::hooks::model::{self, ModelGate};
use crate::{run_invocation, warning};

/// Maximum time an Antigravity lifecycle hook spends scanning workspaces for nested `models`
/// filters, keeping well inside Antigravity's 5 s hook timeout whether or not feedback is queued.
const ANTIGRAVITY_SCAN_BUDGET: Duration = Duration::from_millis(3_500);

/// Outcome of peeking pending Antigravity edit feedback for `hookah config --hook antigravity`.
pub(crate) enum BeforeModelScopes {
    /// Queued feedback items exist; evaluate each distinct originating scope.
    Pending(Vec<PathBuf>),
    /// No pending feedback items exist, so the live hook evaluates zero scopes and returns `{}`.
    Empty,
    /// The feedback queue could not be read; the live hook warns and delivers nothing.
    Unavailable(String),
}

pub(crate) fn before_model_scopes(roots: &[PathBuf], session: &str) -> BeforeModelScopes {
    let Some(root) = roots.first() else {
        return BeforeModelScopes::Empty;
    };
    match HookFeedback::peek_antigravity_scopes(root, session) {
        Ok(scopes) if !scopes.is_empty() => BeforeModelScopes::Pending(scopes),
        Ok(_) => BeforeModelScopes::Empty,
        Err(error) => BeforeModelScopes::Unavailable(feedback_warning(error).trim_end().to_owned()),
    }
}

pub(crate) fn run(stdin: &str, limit: usize) -> Response {
    let arrival_ns = session_model::now_ns();
    let payload = match antigravity::parse(stdin) {
        Ok(payload) => payload,
        Err(error) => return warning(error.to_string()),
    };
    let Some(root) = payload.roots.first() else {
        model::refresh_antigravity_model(&payload.model, arrival_ns);
        return if matches!(payload.event, Event::Stop { .. }) {
            antigravity::stop(None)
        } else {
            antigravity::acknowledge()
        };
    };
    let gate = ModelGate::with_arrival("antigravity", &payload.model, arrival_ns);
    let feedback = || HookFeedback::antigravity(root, &payload.session);
    let scan_deadline = || Some(Instant::now() + ANTIGRAVITY_SCAN_BUDGET);
    match payload.event {
        Event::Start => {
            model::record_antigravity_model_until(
                &payload.roots,
                &payload.model,
                &gate,
                false,
                scan_deadline(),
            );
            let mut response = antigravity::acknowledge();
            for root in &payload.roots {
                let invocation =
                    Invocation::Start(StartRequest::new(root.clone(), &payload.session));
                antigravity::warn(&mut response, &run_invocation(&invocation, limit, &gate));
            }
            response
        }
        Event::Edit(request) => {
            model::refresh_antigravity_model(&payload.model, arrival_ns);
            let scope = model::edit_dir(&request).to_path_buf();
            if !gate.allows(&scope) {
                return antigravity::acknowledge();
            }
            let outcome = run_invocation(&Invocation::Edit(request), limit, &gate);
            let mut response = antigravity::acknowledge();
            antigravity::warn(&mut response, &outcome);
            if let Some(message) = antigravity::edit_feedback(&outcome)
                && let Err(error) = feedback().and_then(|store| store.push_scoped(message, scope))
            {
                response.stderr.push_str(&feedback_warning(error));
            }
            response
        }
        Event::BeforeModel => {
            let pending_scopes =
                HookFeedback::peek_antigravity_scopes(root, &payload.session).unwrap_or_default();
            for scope in &pending_scopes {
                gate.probe_restricted(scope);
            }
            let recorded = model::record_antigravity_model_until(
                &payload.roots,
                &payload.model,
                &gate,
                true,
                scan_deadline(),
            );
            let response = match feedback().and_then(|store| {
                store.take_where(|scope| gate.allows(scope.unwrap_or(root.as_path())))
            }) {
                Ok(messages) if !messages.is_empty() => antigravity::inject(messages.join("\n")),
                Ok(_) => antigravity::acknowledge(),
                Err(error) => Response {
                    stderr: feedback_warning(error),
                    ..antigravity::acknowledge()
                },
            };
            if !recorded && gate.any_restricted() {
                model::record_antigravity_model_if_absent(&payload.model, &gate, true);
            }
            response
        }
        Event::Stop { eligible: true } => {
            model::record_antigravity_model_until(
                &payload.roots,
                &payload.model,
                &gate,
                true,
                scan_deadline(),
            );
            let outcomes = payload
                .roots
                .iter()
                .map(|root| {
                    let request =
                        StopRequest::new(root).with_session(Some(payload.session.clone()));
                    let invocation = Invocation::Stop {
                        request,
                        already_continuing: false,
                    };
                    run_invocation(&invocation, limit, &gate)
                })
                .collect();
            let outcome = merge_outcomes(outcomes, limit);
            let report = blocking_report(&outcome);
            if report.is_none() && !gate.any_allowed() {
                return antigravity::stop(None);
            }
            let claim = feedback()
                .and_then(|store| store.claim_continuation(&payload.prompt, report.is_some()));
            let mut response = match (&claim, report) {
                (Ok(true), Some(report)) => antigravity::stop(Some(format!(
                    "Fix these findings before finishing:\n{report}"
                ))),
                _ => antigravity::stop(None),
            };
            antigravity::warn(&mut response, &outcome);
            match (claim, report) {
                (Err(error), _) => response.stderr.push_str(&feedback_warning(error)),
                (Ok(false), Some(report)) => response.stderr.push_str(&format!("{report}\n")),
                _ => {}
            }
            response
        }
        Event::Stop { eligible: false } => {
            model::record_antigravity_model_until(
                &payload.roots,
                &payload.model,
                &gate,
                true,
                scan_deadline(),
            );
            antigravity::stop(None)
        }
        Event::Ignore => {
            model::refresh_antigravity_model(&payload.model, arrival_ns);
            antigravity::acknowledge()
        }
    }
}

fn feedback_warning(error: std::io::Error) -> String {
    format!("hookah: antigravity could not relay feedback: {error}\n")
}
