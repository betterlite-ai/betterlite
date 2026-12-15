use secrecy::{ExposeSecret as _, SecretString};
use std::sync::{Arc, Mutex, PoisonError};
use subtle::{Choice, ConstantTimeEq as _};
use tokio::sync::OnceCell;

use betterlite_config::sections::guardrail_params::records::Guardrail;
use betterlite_guardrails::guardrail_initializers::presidio::initialize_presidio;
use betterlite_guardrails::guardrail_registry::callback::{CallbackSpec, GuardrailCallback};
use betterlite_guardrails::guardrail_registry::changed::params_changed;

use super::pending::Slot;

pub(super) struct Entry {
    // Only the credential-free row is passed to the registry's serialization helpers.
    pub(super) row: Guardrail,
    pub(super) api_key: Option<SecretString>,
    credentials: Option<SecretString>,
    pub(super) slot: Arc<Slot>,
    pub(super) siblings: usize,
}

fn same_secret(left: Option<&SecretString>, right: Option<&SecretString>) -> Choice {
    match (left, right) {
        (Some(first), Some(second)) => first
            .expose_secret()
            .as_bytes()
            .ct_eq(second.expose_secret().as_bytes()),
        (None, None) => Choice::from(1_u8),
        (Some(_), None) | (None, Some(_)) => Choice::from(0_u8),
    }
}

fn same_guardrail(
    entry: &Entry,
    row: &Guardrail,
    api_key: Option<&SecretString>,
    credentials: Option<&SecretString>,
) -> bool {
    let secrets_match = same_secret(entry.api_key.as_ref(), api_key)
        & same_secret(entry.credentials.as_ref(), credentials);
    if !bool::from(secrets_match) {
        return false;
    }
    if params_changed(Some(&entry.row), row).unwrap_or_else(|error| {
        tracing::error!(%error, "cannot compare guardrails, replacing instance");
        true
    }) || entry.row.guardrail_info != row.guardrail_info
    {
        return false;
    }
    // TypeSafe distinguishes explicit fail_closed from the same value supplied by default.
    let old_fields = entry.row.litellm_params.base.sent_fields();
    let new_fields = row.litellm_params.base.sent_fields();
    match (old_fields, new_fields) {
        (Ok(before), Ok(after)) => {
            before.contains_key("unreachable_fallback")
                == after.contains_key("unreachable_fallback")
        }
        (Err(error), _) | (_, Err(error)) => {
            tracing::error!(%error, "cannot compare guardrails, replacing instance");
            false
        }
    }
}
impl Entry {
    pub(super) fn reconcile(
        previous: Option<Self>,
        mut row: Guardrail,
        callback: &GuardrailCallback,
    ) -> Self {
        let fields = &mut row.litellm_params.base.fields;
        let api_key = fields.api_key.take();
        let credentials = fields.credentials.take();
        let saved = match previous {
            Some(entry) if same_guardrail(&entry, &row, api_key.as_ref(), credentials.as_ref()) => {
                return entry;
            }
            Some(entry) => {
                let slot = entry.slot;
                let fallback = slot.previous.lock().unwrap_or_else(PoisonError::into_inner);
                slot.current.get().unwrap_or(&fallback).clone()
            }
            None => Vec::new(),
        };
        // The handler lists siblings after all primaries. Only Presidio expands into siblings.
        let siblings = if matches!(callback.spec, CallbackSpec::Presidio(_)) {
            match initialize_presidio(&row.litellm_params, Some(&row.guardrail_name)) {
                Ok(roles) => roles.len().saturating_sub(1),
                Err(error) => {
                    tracing::error!(%error, "cannot recover Presidio roles");
                    0
                }
            }
        } else {
            0
        };
        Self {
            row,
            api_key,
            credentials,
            slot: Arc::new(Slot {
                current: OnceCell::new(),
                previous: Mutex::new(saved),
            }),
            siblings,
        }
    }
}
