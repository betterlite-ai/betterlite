#![cfg(test)]

use super::*;

const CEILING: [&str; 6] = [
    "max_budget",
    "max_parallel_requests",
    "tpm_limit",
    "rpm_limit",
    "duration",
    "budget_duration",
];

#[tokio::test]
async fn upperbounds_do_not_fill_defaults() {
    let omitted_recorder = Recorder::default();
    Run::new()
        .with_data(json!({"metadata": {"tier": "gold"}}))
        .with_upperbounds(caps())
        .run(&omitted_recorder)
        .await
        .expect("omitted limits stay omitted");
    let request = find_prepare_request(&omitted_recorder);
    let filled: Vec<&str> = CEILING
        .into_iter()
        .filter(|field| request.contains_key(*field))
        .collect();
    assert!(
        filled.is_empty(),
        "the configured ceiling filled these omitted limits: {filled:?}"
    );

    let ceiling_recorder = Recorder::default();
    Run::new()
        .with_data(json!({"max_budget": 10}))
        .with_upperbounds(caps())
        .run(&ceiling_recorder)
        .await
        .expect("a value equal to the ceiling passes");
    assert!(
        find_prepare_request(&ceiling_recorder).contains_key("max_budget"),
        "the caller's value reaches the prepared patch unchanged"
    );
}

#[tokio::test]
async fn upperbounds_reject_over_ceiling() {
    let budget_recorder = Recorder::default();
    let budget_error = Run::new()
        .with_data(json!({"max_budget": 11}))
        .with_upperbounds(caps())
        .run(&budget_recorder)
        .await
        .err()
        .expect("a value over the ceiling fails");
    assert!(matches!(budget_error, RotationError::Limits(_)));
    assert!(!ran(&budget_recorder, "prepare"));

    let duration_recorder = Recorder::default();
    let duration_error = Run::new()
        .with_data(json!({"duration": "2d"}))
        .with_upperbounds(caps())
        .run(&duration_recorder)
        .await
        .err()
        .expect("a duration over the ceiling fails");
    assert!(matches!(duration_error, RotationError::Limits(_)));
    assert!(!ran(&duration_recorder, "prepare"));
}

#[tokio::test]
async fn alias_only_when_changed() {
    let mut unchanged_recorder = Recorder::default();
    unchanged_recorder.patch = BTreeMap::from([(
        String::from("key_alias"),
        JsonData::String(String::from("primary")),
    )]);
    Run::new()
        .with_data(json!({"key_alias": "primary"}))
        .run(&unchanged_recorder)
        .await
        .expect("an unchanged alias passes");
    assert_eq!(find_alias(&unchanged_recorder), None);

    let mut changed_recorder = Recorder::default();
    changed_recorder.patch = BTreeMap::from([(
        String::from("key_alias"),
        JsonData::String(String::from("renamed")),
    )]);
    Run::new()
        .with_data(json!({"key_alias": "renamed"}))
        .run(&changed_recorder)
        .await
        .expect("a changed alias validates");
    assert_eq!(
        find_alias(&changed_recorder),
        Some(Some(String::from("renamed")))
    );
}

#[tokio::test]
async fn alias_inherited_or_absent() {
    let inherited_recorder = Recorder::default();
    Run::new()
        .with_data(json!({"metadata": {"tier": "silver"}}))
        .run(&inherited_recorder)
        .await
        .expect("an unrelated body validates the inherited alias");
    assert_eq!(find_alias(&inherited_recorder), Some(None));

    let absent_recorder = Recorder::default();
    Run::new()
        .with_existing_alias(None)
        .with_data(json!({"metadata": {"tier": "silver"}}))
        .run(&absent_recorder)
        .await
        .expect("no stored alias needs no validation");
    assert_eq!(find_alias(&absent_recorder), None);
}

#[tokio::test]
async fn unified_policy_without_body() {
    let bodyless_recorder = Recorder::default();
    Run::new()
        .run(&bodyless_recorder)
        .await
        .expect("a bodyless rotation rotates");
    assert_eq!(
        find_policy(&bodyless_recorder),
        PolicyCall {
            regenerate: true,
            empty_body: true,
        }
    );

    let mut failing_recorder = Recorder::default();
    failing_recorder.fail_at = Some("unified_policy");
    let error = Run::new()
        .run(&failing_recorder)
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
