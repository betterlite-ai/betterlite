#![cfg(test)]

use std::sync::Arc;

use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::guardrail_registry::callback::CallbackScoping;
use futures_util::future::BoxFuture;
use tokio::sync::OnceCell;

use super::super::classes::{Pending, resolved};
use crate::guardrail_dispatch::callback::LiveCallback;
use crate::guardrail_dispatch::error::DispatchError;
use crate::guardrail_dispatch::live::LiveGuardrail;

fn callback(name: &str) -> Arc<LiveCallback> {
    let mut settings = GuardrailSettings::default();
    settings.guardrail_name = Some(name.to_owned());
    Arc::new(LiveCallback {
        live: Arc::new(LiveGuardrail::Compression),
        base: Arc::new(GuardrailBase::new(settings, true).unwrap()),
        token: PreCallToken("test".to_owned()),
        scoping: CallbackScoping::default(),
    })
}

#[tokio::test]
async fn classes_presidio_resolution_rolls_back_every_callback_after_one_failure() {
    let previous = callback("guard-pii");
    let previous_slot = Arc::new(OnceCell::new());
    assert!(previous_slot.set(Arc::clone(&previous)).is_ok());
    let replacement = callback("guard-pii");
    let failed_slot = Arc::new(OnceCell::new());
    let build: BoxFuture<'static, Result<Arc<LiveCallback>, DispatchError>> =
        Box::pin(async { Err(DispatchError::NotBuilt { kind: "test" }) });
    let resolved = resolved(vec![
        (
            "pii".to_owned(),
            Pending::Ready {
                callback: replacement,
                prior: Some(Arc::clone(&previous_slot)),
                name: "guard-pii".to_owned(),
            },
        ),
        (
            "pii".to_owned(),
            Pending::New {
                slot: failed_slot,
                prior: Some(previous_slot),
                build,
                name: "guard-pii".to_owned(),
            },
        ),
    ])
    .await;
    assert_eq!(resolved.len(), 2);
    assert!(
        resolved
            .iter()
            .all(|(_id, item)| Arc::ptr_eq(item, &previous))
    );
}

#[tokio::test]
async fn classes_presidio_resolution_does_not_restore_callback_for_different_guardrail_name() {
    let previous = callback("old-name");
    let previous_slot = Arc::new(OnceCell::new());
    assert!(previous_slot.set(previous).is_ok());
    let failed_slot = Arc::new(OnceCell::new());
    let build: BoxFuture<'static, Result<Arc<LiveCallback>, DispatchError>> =
        Box::pin(async { Err(DispatchError::NotBuilt { kind: "test" }) });

    let resolved = resolved(vec![(
        "guardrail-id".to_owned(),
        Pending::New {
            slot: failed_slot,
            prior: Some(previous_slot),
            build,
            name: "new-name".to_owned(),
        },
    )])
    .await;

    assert!(resolved.is_empty());
}
