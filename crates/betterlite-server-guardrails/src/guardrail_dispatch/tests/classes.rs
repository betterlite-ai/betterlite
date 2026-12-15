#![cfg(test)]

use std::sync::{Arc, Mutex};

use betterlite_config::sections::guardrail_params::records::GuardrailDefinitionLocation;
use rstest::rstest;
use tempfile::tempdir;
use tokio::fs;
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
    assert_eq!(slot.current.get().unwrap().len(), 2);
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
    let directory = tempdir().unwrap();
    let path = directory.path().join("recognizers.json");
    let file = serde_json::to_string(&path).unwrap();
    let params = format!(
        r#"{{"guardrail":"presidio","mode":"pre_call","presidio_filter_scope":"input","presidio_ad_hoc_recognizers":{file}}}"#
    );
    let broken = row("pii", &params);
    held.handler()
        .write()
        .await
        .reinitialize_guardrail(&broken, GuardrailDefinitionLocation::Db)
        .unwrap();
    let restored = source.callbacks().await;
    assert_eq!(restored.len(), 3);
    fs::write(&path, "[]").await.unwrap();
    let later = source.callbacks().await;
    assert_eq!(later.len(), 3);
    assert!(
        initial
            .iter()
            .zip(&later)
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

#[rstest]
#[case::add_key("", r#","api_key":"key-a""#)]
#[case::rotate_key(r#","api_key":"key-a""#, r#","api_key":"key-b""#)]
#[case::add_credentials(
    r#","api_key":"key-b""#,
    r#","api_key":"key-b","credentials":"credential-a""#
)]
#[case::rotate_credentials(
    r#","api_key":"key-b","credentials":"credential-a""#,
    r#","api_key":"key-b","credentials":"credential-b""#
)]
#[case::remove_key(
    r#","api_key":"key-b","credentials":"credential-b""#,
    r#","credentials":"credential-b""#
)]
#[case::remove_credentials(r#","credentials":"credential-b""#, "")]
#[tokio::test]
async fn classes_credential_rotation_replaces_only_changed_instances(
    #[case] before: &str,
    #[case] after: &str,
) {
    let settings = ports();
    let held = runtime(&settings);
    let config =
        |fields: &str| format!(r#"{{"guardrail":"tool_policy","mode":"pre_call"{fields}}}"#);
    install(&held, "guard", &config(before)).await;
    let classes = GuardrailClasses::new(Arc::clone(&held), settings).unwrap();
    let previous = classes.live("guard").await.unwrap();
    held.handler()
        .write()
        .await
        .reinitialize_guardrail(
            &row("guard", &config(after)),
            GuardrailDefinitionLocation::Db,
        )
        .unwrap();
    let current = classes.live("guard").await.unwrap();
    assert!(!Arc::ptr_eq(&previous, &current));
    assert!(Arc::ptr_eq(&current, &classes.live("guard").await.unwrap()));
}
