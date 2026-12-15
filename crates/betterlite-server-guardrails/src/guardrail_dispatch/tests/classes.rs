#![cfg(test)]

use std::sync::{Arc, Mutex};

use betterlite_config::sections::guardrail_params::records::GuardrailDefinitionLocation;
use rstest::rstest;
use tempfile::tempdir;
use tokio::fs;
use tokio::sync::OnceCell;

use super::super::classes::pending::{Pending, Slot};
use super::super::error::DispatchError;
use super::{PERMISSION, POLICY, install, install_named, ports, row, row_named, runtime};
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
    let registered = {
        let handler = held.handler().read().await;
        held.registry()
            .get_initialized_guardrail_callback(&handler, "guard-tools")
            .unwrap()
    };
    assert_eq!(Arc::weak_count(&registered), 1);
    let old_registration = Arc::downgrade(&registered);
    drop(registered);
    held.handler()
        .write()
        .await
        .reinitialize_guardrail(&row("tools", PERMISSION), GuardrailDefinitionLocation::Db)
        .unwrap();
    let current = classes.live("tools").await.unwrap();
    assert!(current.overrides().request.pre_call);
    assert!(old_registration.upgrade().is_none());
    assert!(first.upgrade().is_none());
    assert!(second.upgrade().is_none());
}

#[tokio::test]
async fn classes_duplicate_replacements_keep_their_own_revisions() {
    let settings = ports();
    let held = runtime(&settings);
    install_named(&held, "first", "shared", PERMISSION).await;
    install_named(&held, "second", "shared", PERMISSION).await;
    let classes = Arc::new(GuardrailClasses::new(Arc::clone(&held), settings).unwrap());
    let first = classes.live("first").await.unwrap();
    let original = classes.live("second").await.unwrap();
    let updated = row_named(
        "second",
        "shared",
        r#"{"guardrail":"presidio","mode":"pre_call","output_parse_pii":true}"#,
    );
    held.handler()
        .write()
        .await
        .reinitialize_guardrail(&updated, GuardrailDefinitionLocation::Db)
        .unwrap();
    let current = classes.live("second").await.unwrap();
    assert!(!Arc::ptr_eq(&original, &current));
    assert!(Arc::ptr_eq(
        &current,
        &classes.live("second").await.unwrap()
    ));
    assert!(Arc::ptr_eq(
        &first,
        &classes.by_name("shared").await.unwrap()
    ));
    let listed = classes.callbacks().callbacks().await;
    assert_eq!(listed.len(), 4);
    assert_eq!(listed[0].class_name(), "ToolPermissionGuardrail");
    assert_eq!(listed[3].class_name(), "_OPTIONAL_PresidioPIIMasking");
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

#[tokio::test]
async fn classes_presidio_explicit_retry_enables_output_masking() {
    let settings = ports();
    let held = runtime(&settings);
    let input_only =
        r#"{"guardrail":"presidio","mode":"pre_call","presidio_filter_scope":"input"}"#;
    install(&held, "pii", input_only).await;
    let classes = Arc::new(GuardrailClasses::new(Arc::clone(&held), settings).unwrap());
    let source = classes.callbacks();
    let initial = source.callbacks().await;
    assert_eq!(initial.len(), 1);
    let directory = tempdir().unwrap();
    let path = directory.path().join("recognizers.json");
    let file = serde_json::to_string(&path).unwrap();
    let params = format!(
        r#"{{"guardrail":"presidio","mode":"pre_call","presidio_filter_scope":"both","presidio_ad_hoc_recognizers":{file}}}"#
    );
    let update = row("pii", &params);
    held.handler()
        .write()
        .await
        .reinitialize_guardrail(&update, GuardrailDefinitionLocation::Db)
        .unwrap();
    let rejected = source.callbacks().await;
    assert!(Arc::ptr_eq(&initial[0], &rejected[0]));
    fs::write(&path, "[]").await.unwrap();
    assert_eq!(source.callbacks().await.len(), 1);
    held.handler()
        .write()
        .await
        .reinitialize_guardrail(&update, GuardrailDefinitionLocation::Db)
        .unwrap();
    let retried = source.callbacks().await;
    assert_eq!(retried.len(), 2);
    assert!(!Arc::ptr_eq(&initial[0], &retried[0]));
    assert!(retried[1].overrides().post_call.success);
    assert!(Arc::ptr_eq(&retried[1], &source.callbacks().await[1]));
}
