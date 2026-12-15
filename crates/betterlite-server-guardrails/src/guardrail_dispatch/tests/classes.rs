#![cfg(test)]

use std::sync::{Arc, Mutex};

use betterlite_config::sections::guardrail_params::records::GuardrailDefinitionLocation;
use tokio::sync::OnceCell;

use super::super::classes::pending::{Pending, Slot};
use super::super::error::DispatchError;
use super::{PERMISSION, POLICY, install, ports, row, runtime};
use crate::guardrail_dispatch::classes::GuardrailClasses;

#[tokio::test]
async fn classes_presidio_resolution_rolls_back_every_callback_after_one_failure() {
    let settings = ports();
    let held = runtime(&settings);
    install(&held, "pii", PERMISSION).await;
    install(&held, "other", POLICY).await;
    let classes = GuardrailClasses::new(held, settings).unwrap();
    let previous = classes.selected("guard-pii").await.unwrap();
    let replacement = classes.selected("guard-other").await.unwrap();
    let slot = Arc::new(Slot {
        current: OnceCell::new(),
        previous: Mutex::new(vec![Arc::clone(&previous), Arc::clone(&previous)]),
    });
    let pending = Pending {
        name: "guard-pii".to_owned(),
        slot: Arc::clone(&slot),
        builds: vec![
            Box::pin(async move { Ok(replacement) }),
            Box::pin(async { Err(DispatchError::NotBuilt { kind: "test" }) }),
        ],
    };
    let restored = pending.resolve().await;
    assert!(slot.current.get().is_none());
    assert_eq!(restored.len(), 2);
    assert!(restored.iter().all(|item| Arc::ptr_eq(item, &previous)));
}

#[tokio::test]
async fn classes_presidio_failed_input_only_update_keeps_output_hooks() {
    let settings = ports();
    let held = runtime(&settings);
    install(
        &held,
        "pii",
        r#"{"guardrail":"presidio","mode":"pre_call","output_parse_pii":true}"#,
    )
    .await;
    let classes = Arc::new(GuardrailClasses::new(Arc::clone(&held), settings).unwrap());
    let source = classes.callbacks();
    let initial = source.callbacks().await;
    assert_eq!(initial.len(), 3);
    let broken = row(
        "pii",
        concat!(
            r#"{"guardrail":"presidio","mode":"pre_call","presidio_filter_scope":"input","#,
            r#""presidio_ad_hoc_recognizers":"missing-recognizers.json"}"#
        ),
    );
    held.handler()
        .write()
        .await
        .reinitialize_guardrail(&broken, GuardrailDefinitionLocation::Db)
        .unwrap();
    let restored = source.callbacks().await;
    assert_eq!(restored.len(), 3);
    assert!(
        initial
            .iter()
            .zip(&restored)
            .all(|(old, current)| Arc::ptr_eq(old, current))
    );
}

#[tokio::test]
async fn classes_repeated_updates_release_superseded_instances() {
    let settings = ports();
    let held = runtime(&settings);
    install(&held, "tools", PERMISSION).await;
    let classes = GuardrailClasses::new(Arc::clone(&held), settings).unwrap();
    let first = Arc::downgrade(&classes.live("tools").await.unwrap());
    held.handler()
        .write()
        .await
        .reinitialize_guardrail(&row("tools", POLICY), GuardrailDefinitionLocation::Db)
        .unwrap();
    let second = Arc::downgrade(&classes.live("tools").await.unwrap());
    held.handler()
        .write()
        .await
        .reinitialize_guardrail(&row("tools", PERMISSION), GuardrailDefinitionLocation::Db)
        .unwrap();
    let current = classes.live("tools").await.unwrap();
    assert!(current.overrides().request.pre_call);
    assert!(first.upgrade().is_none());
    assert!(second.upgrade().is_none());
}
