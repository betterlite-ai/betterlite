#![cfg(test)]

use super::*;

#[tokio::test]
async fn upperbounds_do_not_fill_defaults() {
    let recorder = Recorder::default();
    let run = Run::new()
        .with_data(json!({"metadata": {"tier": "gold"}}))
        .with_upperbounds(caps());
    run.run(&recorder)
        .await
        .expect("omitted limits stay omitted");
    let request = find_prepare_request(&recorder);
    for field in [
        "max_budget",
        "max_parallel_requests",
        "tpm_limit",
        "rpm_limit",
        "duration",
        "budget_duration",
    ] {
        assert!(
            !request.contains_key(field),
            "{field} must not be filled from the configured ceiling"
        );
    }

    let recorder = Recorder::default();
    Run::new()
        .with_data(json!({"max_budget": 10}))
        .with_upperbounds(caps())
        .run(&recorder)
        .await
        .expect("a value equal to the ceiling passes");
    assert!(
        find_prepare_request(&recorder).contains_key("max_budget"),
        "the caller's value reaches the prepared patch unchanged"
    );

    let recorder = Recorder::default();
    let error = Run::new()
        .with_data(json!({"max_budget": 11}))
        .with_upperbounds(caps())
        .run(&recorder)
        .await
        .err()
        .expect("a value over the ceiling fails");
    assert!(matches!(error, RotationError::Limits(_)));
    assert!(!ran(&recorder, "prepare"));

    let recorder = Recorder::default();
    let error = Run::new()
        .with_data(json!({"duration": "2d"}))
        .with_upperbounds(caps())
        .run(&recorder)
        .await
        .err()
        .expect("a duration over the ceiling fails");
    assert!(matches!(error, RotationError::Limits(_)));
    assert!(!ran(&recorder, "prepare"));
}

#[tokio::test]
async fn alias_only_when_changed() {
    let mut recorder = Recorder::default();
    recorder.patch = BTreeMap::from([(
        String::from("key_alias"),
        JsonData::String(String::from("primary")),
    )]);
    Run::new()
        .with_data(json!({"key_alias": "primary"}))
        .run(&recorder)
        .await
        .expect("an unchanged alias passes");
    assert_eq!(find_alias(&recorder), None);

    let mut recorder = Recorder::default();
    recorder.patch = BTreeMap::from([(
        String::from("key_alias"),
        JsonData::String(String::from("renamed")),
    )]);
    Run::new()
        .with_data(json!({"key_alias": "renamed"}))
        .run(&recorder)
        .await
        .expect("a changed alias validates");
    assert_eq!(find_alias(&recorder), Some(Some(String::from("renamed"))));

    let recorder = Recorder::default();
    Run::new()
        .with_data(json!({"metadata": {"tier": "silver"}}))
        .run(&recorder)
        .await
        .expect("an unrelated body validates the inherited alias");
    assert_eq!(find_alias(&recorder), Some(None));

    let recorder = Recorder::default();
    Run::new()
        .with_existing_alias(None)
        .with_data(json!({"metadata": {"tier": "silver"}}))
        .run(&recorder)
        .await
        .expect("no stored alias needs no validation");
    assert_eq!(find_alias(&recorder), None);
}

#[tokio::test]
async fn unified_policy_without_body() {
    let recorder = Recorder::default();
    Run::new()
        .run(&recorder)
        .await
        .expect("a bodyless rotation rotates");
    assert_eq!(find_policy(&recorder), (true, true));

    let mut recorder = Recorder::default();
    recorder.fail_at = Some("unified_policy");
    let error = Run::new()
        .run(&recorder)
        .await
        .err()
        .expect("the policy hook fails without a body");
    assert!(matches!(
        error,
        RotationError::Effect {
            effect: "unified_policy",
            ..
        }
    ));
}

#[tokio::test]
async fn permissions_after_policy() {
    let mut recorder = Recorder::default();
    recorder.fail_at = Some("unified_policy");
    let error = Run::new()
        .with_data(json!({"object_permission": {"mcp_servers": []}}))
        .run(&recorder)
        .await
        .err()
        .expect("the policy hook fails");
    assert!(matches!(
        error,
        RotationError::Effect {
            effect: "unified_policy",
            ..
        }
    ));
    assert!(
        !ran(&recorder, "object_permission"),
        "object permissions persist only after the policy allows the key"
    );
    assert!(!ran(&recorder, "archive"));
}

#[tokio::test]
async fn jwt_mapping_snapshot_before_write() {
    let mut recorder = Recorder::default();
    recorder.fail_at = Some("archive");
    let error = Run::new()
        .run(&recorder)
        .await
        .err()
        .expect("the archive write fails");
    assert!(matches!(error, RotationError::Writes(_)));
    assert_order(&recorder, "jwt_mapping_keys", "archive");
    assert_order(&recorder, "jwt_mapping_keys", "update_token");
    assert!(!ran(&recorder, "update_token"));
}
