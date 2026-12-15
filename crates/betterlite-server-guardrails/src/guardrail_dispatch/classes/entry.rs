use secrecy::{ExposeSecret as _, SecretString};
use std::ptr;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use subtle::{Choice, ConstantTimeEq as _};
use tokio::sync::OnceCell;

use betterlite_config::sections::guardrail_params::records::Guardrail;
use betterlite_guardrails::guardrail_initializers::presidio::initialize_presidio;
use betterlite_guardrails::guardrail_registry::callback::{CallbackSpec, GuardrailCallback};
use betterlite_guardrails::guardrail_registry::changed::params_changed;
use betterlite_guardrails::guardrail_registry::handler::InMemoryGuardrailHandler;
use betterlite_guardrails::guardrail_registry::registry::GuardrailRegistry;
use betterlite_guardrails::guardrail_registry::rows::GuardrailRows;

use super::pending::Slot;

pub(super) struct Entry {
    // Only the credential-free row is passed to the registry's serialization helpers.
    pub(super) row: Guardrail,
    pub(super) api_key: Option<SecretString>,
    credentials: Option<SecretString>,
    pub(super) slot: Arc<Slot>,
    pub(super) siblings: usize,
    replacement: Option<Revision>,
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

// A weak handle keeps the registry allocation distinct without retaining its configuration.
enum Revision {
    Primary(Weak<GuardrailCallback>),
    Duplicate(DuplicateIdentity),
}

// Only the first Arc is public, so track both allocations for a duplicate name.
#[derive(PartialEq, Eq)]
struct DuplicateIdentity {
    callback: usize,
    name: Option<usize>,
}

impl From<&GuardrailCallback> for DuplicateIdentity {
    fn from(callback: &GuardrailCallback) -> Self {
        let label = callback.base.settings.guardrail_name.as_deref();
        Self {
            callback: ptr::from_ref(callback).addr(),
            name: label.map(|text| text.as_ptr().addr()),
        }
    }
}

impl Revision {
    fn capture<R>(
        registry: &GuardrailRegistry<R>,
        handler: &InMemoryGuardrailHandler,
        name: &str,
        callback: &GuardrailCallback,
    ) -> Self
    where
        R: GuardrailRows,
    {
        let registered = registry.get_initialized_guardrail_callback(handler, name);
        match registered {
            Some(primary) if ptr::addr_eq(Arc::as_ptr(&primary), ptr::from_ref(callback)) => {
                Self::Primary(Arc::downgrade(&primary))
            }
            Some(_) | None => Self::Duplicate(DuplicateIdentity::from(callback)),
        }
    }

    fn matches(&self, callback: &GuardrailCallback) -> bool {
        match self {
            Self::Primary(registered) => ptr::addr_eq(registered.as_ptr(), ptr::from_ref(callback)),
            Self::Duplicate(identity) => *identity == DuplicateIdentity::from(callback),
        }
    }
}

fn sibling_count(row: &Guardrail, callback: &GuardrailCallback) -> usize {
    if !matches!(callback.spec, CallbackSpec::Presidio(_)) {
        return 0;
    }
    match initialize_presidio(&row.litellm_params, Some(&row.guardrail_name)) {
        Ok(roles) => roles.len().saturating_sub(1),
        Err(error) => {
            tracing::error!(%error, "cannot recover Presidio roles");
            0
        }
    }
}

impl Entry {
    pub(super) fn reconcile<R>(
        previous: Option<Self>,
        mut row: Guardrail,
        callback: &GuardrailCallback,
        registry: &GuardrailRegistry<R>,
        handler: &InMemoryGuardrailHandler,
    ) -> Self
    where
        R: GuardrailRows,
    {
        let fields = &mut row.litellm_params.base.fields;
        let api_key = fields.api_key.take();
        let credentials = fields.credentials.take();
        let saved = match previous {
            Some(entry)
                if same_guardrail(&entry, &row, api_key.as_ref(), credentials.as_ref())
                    && entry
                        .replacement
                        .as_ref()
                        .is_none_or(|revision| revision.matches(callback)) =>
            {
                return entry;
            }
            Some(entry) => {
                let slot = entry.slot;
                let fallback = slot.previous.lock().unwrap_or_else(PoisonError::into_inner);
                slot.current.get().unwrap_or(&fallback).clone()
            }
            None => Vec::new(),
        };
        // A rejected replacement must stay restored until the operator registers a new callback.
        let replacement = (!saved.is_empty())
            .then(|| Revision::capture(registry, handler, &row.guardrail_name, callback));
        let siblings = sibling_count(&row, callback);
        Self {
            row,
            api_key,
            credentials,
            slot: Arc::new(Slot {
                current: OnceCell::new(),
                previous: Mutex::new(saved),
            }),
            siblings,
            replacement,
        }
    }
}
