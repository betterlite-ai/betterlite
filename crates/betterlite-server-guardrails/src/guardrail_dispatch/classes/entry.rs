use std::sync::Arc;
use tokio::sync::OnceCell;

use betterlite_config::sections::guardrail_params::records::Guardrail;
use betterlite_guardrails::guardrail_initializers::presidio::initialize_presidio;
use betterlite_guardrails::guardrail_registry::callback::{CallbackSpec, GuardrailCallback};
use betterlite_guardrails::guardrail_registry::changed::params_changed;

use super::Slot;
use super::callback::LiveCallback;

pub(super) struct Entry {
    pub(super) row: Guardrail,
    pub(super) primary: Slot,
    pub(super) siblings: Vec<Slot>,
    pub(super) fallback: Option<Box<Entry>>,
}

fn same_guardrail(entry: &Entry, row: &Guardrail) -> bool {
    if params_changed(Some(&entry.row), row).unwrap_or_else(|error| {
        tracing::error!(%error,"cannot compare guardrails, replacing instance");
        true
    }) || entry.row.guardrail_info != row.guardrail_info
    {
        return false;
    }
    let old_fields = entry.row.litellm_params.base.sent_fields();
    let new_fields = row.litellm_params.base.sent_fields();
    match (old_fields, new_fields) {
        (Ok(before), Ok(after)) => before == after,
        (Err(error), _) | (_, Err(error)) => {
            tracing::error!(%error,"cannot compare guardrails, replacing instance");
            false
        }
    }
}
impl Entry {
    pub(super) fn reconcile(
        previous: Option<Self>,
        row: Guardrail,
        callback: &GuardrailCallback,
    ) -> Self {
        let candidate = match previous {
            Some(entry) if same_guardrail(&entry, &row) => return entry,
            other => other,
        };
        let mut prior = candidate.and_then(|mut entry| match entry.primary.get() {
            Some(_) => Some(entry),
            None => entry.fallback.take().map(|inner| *inner),
        });
        if let Some(entry) = &mut prior {
            entry.fallback = None;
        }
        // Only Presidio expands into siblings. The handler exposes them after all primaries.
        let mut siblings = Vec::new();
        if matches!(callback.spec, CallbackSpec::Presidio(_)) {
            match initialize_presidio(&row.litellm_params, Some(&row.guardrail_name)) {
                Ok(roles) => {
                    siblings.extend(roles.iter().skip(1).map(|_role| Arc::new(OnceCell::new())));
                }
                Err(error) => tracing::error!(%error,"cannot recover Presidio roles"),
            }
        }
        Self {
            row,
            primary: Arc::new(OnceCell::new()),
            siblings,
            fallback: prior.map(Box::new),
        }
    }
}
