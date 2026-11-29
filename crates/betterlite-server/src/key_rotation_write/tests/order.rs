#![cfg(test)]

use super::*;

#[tokio::test]
async fn ownership_org_estimate_batch_budget_guard_order() {
    let recorder = Recorder::default();
    let run = Run::new()
        .with_data(json!({"organization_id": "org-2", "end_user_budget_id": "budget-2"}))
        .with_caller_role(UserRole::InternalUser);
    run.run(&recorder).await.expect("the rotation succeeds");
    assert_eq!(
        recorder.names(),
        vec![
            "organization",
            "output_token_estimates",
            "batch_limits",
            "end_user_budget",
            "update_hook",
            "prepare",
            "validate_alias",
            "unified_policy",
            "object_permission",
            "jwt_mapping_keys",
            "archive",
            "update_token",
            "invalidate_permissions",
            "delete_key_cache",
            "evict_mappings",
            "sync_groups",
            "queue_rotated",
        ],
        "the guards run first, in LiteLLM's order, then the write steps"
    );
    let calls = recorder.calls();
    let budget = calls.into_iter().find_map(|call| {
        if let Call::EndUserBudget {
            requested,
            existing,
        } = call
        {
            Some((requested, existing))
        } else {
            None
        }
    });
    assert_eq!(
        budget,
        Some((Some(String::from("budget-2")), None)),
        "the requested id is read from the body and the stored one from metadata"
    );
}

#[tokio::test]
async fn ownership_org_guard_skips_unchanged_and_admin_orgs() {
    let changed_org = Run::new()
        .with_data(json!({"organization_id": "org-2"}))
        .with_caller_role(UserRole::InternalUser);
    let recorder = Recorder::default();
    changed_org.run(&recorder).await.expect("membership passes");
    assert_eq!(find_organization(&recorder), Some(String::from("org-2")));

    let same_org = Run::new()
        .with_data(json!({"organization_id": "org-1"}))
        .with_caller_role(UserRole::InternalUser);
    let recorder = Recorder::default();
    same_org
        .run(&recorder)
        .await
        .expect("the rotation succeeds");
    assert_eq!(find_organization(&recorder), None);

    let admin = Run::new().with_data(json!({"organization_id": "org-2"}));
    let recorder = Recorder::default();
    admin
        .run(&recorder)
        .await
        .expect("the admin skips membership");
    assert_eq!(find_organization(&recorder), None);
}

#[tokio::test]
async fn ownership_org_estimate_batch_budget_failures_stop_later_guards() {
    let mut recorder = Recorder::default();
    recorder.fail_at = Some("organization");
    let error = Run::new()
        .with_data(json!({"organization_id": "org-2"}))
        .with_caller_role(UserRole::InternalUser)
        .run(&recorder)
        .await
        .err()
        .expect("the organization guard fails");
    assert!(matches!(
        error,
        RotationError::Effect {
            effect: "organization",
            ..
        }
    ));
    assert!(!ran(&recorder, "output_token_estimates"));

    let mut recorder = Recorder::default();
    recorder.fail_at = Some("output_token_estimates");
    let error = Run::new()
        .with_data(json!({"metadata": {"tier": "gold"}}))
        .run(&recorder)
        .await
        .err()
        .expect("the estimate gate fails");
    assert!(matches!(
        error,
        RotationError::Effect {
            effect: "output_token_estimates",
            ..
        }
    ));
    assert!(!ran(&recorder, "batch_limits"));
    assert!(!ran(&recorder, "end_user_budget"));
}

#[tokio::test]
async fn random_before_update_policy() {
    let filled = Arc::new(Mutex::new(0_usize));
    let mut recorder = Recorder::default();
    recorder.fail_at = Some("update_hook");
    let error = Run::new()
        .with_data(json!({"metadata": {"tier": "gold"}}))
        .execute_with(
            &recorder,
            &TestPolicy { allow: true },
            &CountingRandom {
                byte: 0,
                filled: Arc::clone(&filled),
            },
        )
        .await
        .err()
        .expect("the update hook fails");
    assert!(matches!(
        error,
        RotationError::Effect {
            effect: "update_hook",
            ..
        }
    ));
    assert_eq!(
        *filled.lock().expect("the counter lock"),
        16,
        "the new secret is generated before the update policy runs"
    );

    let filled = Arc::new(Mutex::new(0_usize));
    let mut recorder = Recorder::default();
    recorder.fail_at = Some("unified_policy");
    let error = Run::new()
        .execute_with(
            &recorder,
            &TestPolicy { allow: true },
            &CountingRandom {
                byte: 0,
                filled: Arc::clone(&filled),
            },
        )
        .await
        .err()
        .expect("the unified policy fails");
    assert!(matches!(
        error,
        RotationError::Effect {
            effect: "unified_policy",
            ..
        }
    ));
    assert_eq!(*filled.lock().expect("the counter lock"), 16);
}

#[tokio::test]
async fn archive_grace_key_write_order() {
    let recorder = Recorder::default();
    let run = Run::new().with_grace("1h");
    run.run(&recorder).await.expect("the rotation succeeds");
    assert_order(&recorder, "archive", "deprecated");
    assert_order(&recorder, "deprecated", "update_token");
    let (old, new, revoke_at) = find_deprecated(&recorder).expect("the overlap row is written");
    assert_eq!(old, old_hash());
    assert_eq!(revoke_at, run.now + TimeDelta::hours(1));
    let queue = find_queue(&recorder);
    assert_eq!(new, hash_token(&queue.2));
}

#[tokio::test]
async fn key_update_none_failure() {
    let mut recorder = Recorder::default();
    recorder.update = TokenUpdate::Missing;
    let error = Run::new()
        .with_grace("1h")
        .run(&recorder)
        .await
        .err()
        .expect("a missing updated row fails");
    assert!(matches!(error, RotationError::MissingTokenId));
    assert_order(&recorder, "archive", "update_token");
    assert_order(&recorder, "deprecated", "update_token");
    assert!(!ran(&recorder, "invalidate_permissions"));
    assert!(!ran(&recorder, "delete_key_cache"));
    assert!(!ran(&recorder, "evict_mappings"));
    assert!(!ran(&recorder, "sync_groups"));
    assert!(!ran(&recorder, "queue_rotated"));
}

#[tokio::test]
async fn soft_budget_does_not_gain_a_transaction() {
    let recorder = Recorder::default();
    Run::new()
        .with_data(json!({"soft_budget": 5, "metadata": {"tier": "gold"}}))
        .run(&recorder)
        .await
        .expect("the rotation succeeds");
    assert_eq!(
        recorder.names(),
        vec![
            "output_token_estimates",
            "batch_limits",
            "end_user_budget",
            "update_hook",
            "prepare",
            "validate_alias",
            "unified_policy",
            "object_permission",
            "jwt_mapping_keys",
            "archive",
            "update_token",
            "invalidate_permissions",
            "delete_key_cache",
            "evict_mappings",
            "sync_groups",
            "queue_rotated",
        ],
        "soft_budget is prepared like any other field and never opens a second write"
    );
    let request = find_prepare_request(&recorder);
    assert!(
        request.contains_key("soft_budget"),
        "the prepared patch keeps the caller's soft budget"
    );
}

#[tokio::test]
async fn permission_key_mapping_cache_order() {
    let recorder = Recorder::default();
    Run::new()
        .run(&recorder)
        .await
        .expect("the rotation succeeds");
    assert_order(&recorder, "invalidate_permissions", "delete_key_cache");
    assert_order(&recorder, "delete_key_cache", "evict_mappings");
    assert_eq!(
        find_invalidate(&recorder),
        [
            Some(String::from("perm-old")),
            Some(String::from("perm-new"))
        ]
    );
    assert_eq!(
        find_update(&recorder).get("object_permission_id"),
        Some(&JsonData::String(String::from("perm-new")))
    );
    let delete = recorder.calls().into_iter().find_map(|call| {
        if let Call::DeleteKeyCache(hashed) = call {
            Some(hashed)
        } else {
            None
        }
    });
    assert_eq!(delete, Some(hash_token_if_needed(OLD_KEY)));
    let evict = recorder.calls().into_iter().find_map(|call| {
        if let Call::Evict(keys) = call {
            Some(keys)
        } else {
            None
        }
    });
    assert_eq!(evict, Some(vec![String::from("jwt-key")]));
}

#[tokio::test]
async fn group_sync_after_credential_invalidation() {
    let recorder = Recorder::default();
    Run::new()
        .run(&recorder)
        .await
        .expect("the rotation succeeds");
    assert_order(&recorder, "delete_key_cache", "sync_groups");
    assert_order(&recorder, "evict_mappings", "sync_groups");
    let (previous, new, update, existing) = find_sync(&recorder);
    assert_eq!(previous, old_hash());
    assert_eq!(new, hash_token(&find_queue(&recorder).2));
    assert_eq!(update, GroupUpdate::Missing);
    assert_eq!(existing, Some(vec![String::from("group-1")]));

    let recorder = Recorder::default();
    Run::new()
        .with_data(json!({"access_group_ids": ["group-1", "group-2"]}))
        .run(&recorder)
        .await
        .expect("the rotation succeeds");
    assert_eq!(find_sync(&recorder).2, GroupUpdate::Groups);

    let recorder = Recorder::default();
    Run::new()
        .with_data(json!({"access_group_ids": null}))
        .run(&recorder)
        .await
        .expect("the rotation succeeds");
    assert_eq!(find_sync(&recorder).2, GroupUpdate::Cleared);

    let recorder = Recorder::default();
    Run::new()
        .with_data(json!({"metadata": {"tier": "gold"}}))
        .run(&recorder)
        .await
        .expect("the rotation succeeds");
    assert_eq!(find_sync(&recorder).2, GroupUpdate::Absent);

    let mut recorder = Recorder::default();
    recorder.fail_at = Some("sync_groups");
    let error = Run::new()
        .run(&recorder)
        .await
        .err()
        .expect("the group swap fails after the credential swap");
    assert!(matches!(
        error,
        RotationError::Effect {
            effect: "sync_groups",
            ..
        }
    ));
    assert!(ran(&recorder, "invalidate_permissions"));
    assert!(ran(&recorder, "delete_key_cache"));
    assert!(ran(&recorder, "evict_mappings"));
    assert!(!ran(&recorder, "queue_rotated"));
}
