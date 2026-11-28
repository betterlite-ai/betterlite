#![cfg(test)]

mod postgres_support;
mod support;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_auth::auth_key_lookup::jwt::JwtMappingSource as _;
use betterlite_auth::auth_read::jwt_rows::JwtMappingFilter;

use crate::audit_events::enums::{AuditAction, AuditTable};
use crate::audit_events::identity::CallerIdentity;
use crate::audit_events::record::AuditRecordError;
use crate::bulk_team_removal::caller::RemovalCaller;
use crate::bulk_team_removal::postgres::BATCH_TX_TIMEOUT;
use crate::bulk_team_removal::removal::RemovalTables;
use crate::key_archive::clock::SystemArchiveClock;
use crate::key_events::deleted::DeletedAuditError;
use crate::user_bulk_delete::audit::{
    AUDIT_LOG_CONCURRENCY, DeletedKeyAudit as _, KeyEventDeletedAudit, UserDeletionAudit as _,
    user_row_dump,
};
use crate::user_bulk_delete::error::UserBatchError;
use crate::user_bulk_delete::fixtures::batch::fixture;
use crate::user_bulk_delete::fixtures::memory::{FailurePoint, MemorySeed};
use crate::user_bulk_delete::postgres::PostgresUserBatch;
use crate::user_bulk_delete::preflight::{caller_admin_org_ids, teams_of};
use crate::user_bulk_delete::session::{BatchRequest, OrgAdminFilter, UserBatchSession as _};
use crate::user_bulk_delete::tables::UserBatchDeletion;
use postgres_support::{
    COUNT_ARCHIVED, COUNT_INVITATIONS, COUNT_KEYS, COUNT_ORG_MEMBERSHIPS, COUNT_TEAM_MEMBERSHIPS,
    COUNT_USERS, INSERT_BUDGET, INSERT_FAILURE, INSERT_INVITATION, INSERT_KEY, INSERT_ORG,
    INSERT_ORG_MEMBERSHIP, INSERT_TEAM, INSERT_TEAM_MEMBERSHIP, INSERT_USER, PostgresHarness,
    SELECT_ROSTER, StaticJwt,
};

use support::{
    RecordingKeyScheduler, auth, change, delete, details, emails, events, failing, fixture_with,
    grant, jwt_mapping, key, key_audit, key_event_caller, matching, membership, position, problem,
    proxy_admin, successes, team, teams_removed, user, user_with_permission,
};

#[tokio::test]
async fn proxy_admin_skips_org_lookup() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &[])],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture_with(seed);
    let results = delete(&fixture, &["u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    assert_eq!(successes(&results), [true]);
    assert!(matching(&events(&fixture), "org-admin-read").is_empty());
    assert!(matching(&events(&fixture), "target-orgs-read").is_empty());
}

#[tokio::test]
async fn membership_grants_not_role_label() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &[])],
        org_memberships: vec![
            grant("admin", "org1", "org_admin"),
            grant("u1", "org1", "internal_user"),
        ],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture_with(seed);
    let caller = auth(&[("user_id", "admin"), ("user_role", "internal_user")]);
    let results = delete(&fixture, &["u1"], &caller, &change(None, None))
        .await
        .unwrap();
    assert_eq!(successes(&results), [true]);
    assert_eq!(
        matching(&events(&fixture), "org-admin-read"),
        ["org-admin-read:admin"]
    );
}

#[tokio::test]
async fn unbound_caller_forbidden() {
    let fixture = fixture_with(MemorySeed::default());
    let caller = auth(&[("user_role", "internal_user")]);
    let error = delete(&fixture, &["u1"], &caller, &change(None, None))
        .await
        .unwrap_err();
    let (status, detail) = problem(error);
    assert_eq!(status, 403);
    assert_eq!(
        detail,
        "Only PROXY_ADMIN or ORG_ADMIN users may delete users."
    );
    assert!(matching(&events(&fixture), "org-admin-read").is_empty());
    assert!(matching(&events(&fixture), "begin").is_empty());
    let empty = auth(&[("user_id", ""), ("user_role", "internal_user")]);
    let (empty_status, _) = problem(
        delete(&fixture, &["u1"], &empty, &change(None, None))
            .await
            .unwrap_err(),
    );
    assert_eq!(empty_status, 403);
    assert!(matching(&events(&fixture), "org-admin-read").is_empty());
}

#[tokio::test]
async fn no_admin_memberships_problem() {
    let fixture = fixture_with(MemorySeed::default());
    let caller = auth(&[("user_id", "admin"), ("user_role", "internal_user")]);
    let error = delete(&fixture, &["u1"], &caller, &change(None, None))
        .await
        .unwrap_err();
    let (status, detail) = problem(error);
    assert_eq!(status, 403);
    assert_eq!(
        detail,
        "Only PROXY_ADMIN or ORG_ADMIN users may delete users."
    );
    assert_eq!(
        matching(&events(&fixture), "org-admin-read"),
        ["org-admin-read:admin"]
    );
}

#[tokio::test]
async fn target_all_orgs_required() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &[])],
        org_memberships: vec![
            grant("admin", "org1", "org_admin"),
            grant("u1", "org1", "internal_user"),
            grant("u1", "org2", "internal_user"),
        ],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture_with(seed);
    let caller = auth(&[("user_id", "admin"), ("user_role", "internal_user")]);
    let results = delete(&fixture, &["u1"], &caller, &change(None, None))
        .await
        .unwrap();
    assert_eq!(successes(&results), [false]);
    assert_eq!(
        details(&results),
        [Some(
            "User u1 is not within your admin scope. Only PROXY_ADMIN may delete users outside your administered organizations.".to_owned()
        )]
    );
    assert!(matching(&events(&fixture), "begin").is_empty());
}

#[tokio::test]
async fn orgless_target_denied() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &[])],
        org_memberships: vec![grant("admin", "org1", "org_admin")],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture_with(seed);
    let caller = auth(&[("user_id", "admin"), ("user_role", "internal_user")]);
    let results = delete(&fixture, &["u1"], &caller, &change(None, None))
        .await
        .unwrap();
    assert_eq!(successes(&results), [false]);
    assert_eq!(
        details(&results),
        [Some(
            "User u1 is not within your admin scope. Only PROXY_ADMIN may delete users outside your administered organizations.".to_owned()
        )]
    );
}

#[tokio::test]
async fn missing_target_row() {
    let fixture = fixture_with(MemorySeed::default());
    let results = delete(&fixture, &["ghost"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    assert_eq!(
        details(&results),
        [Some("User id=ghost not found".to_owned())]
    );
    assert!(matching(&events(&fixture), "begin").is_empty());
}

#[tokio::test]
async fn sorted_candidates() {
    let seed = MemorySeed {
        users: vec![
            user("u1", Some("u1@example.com"), &[]),
            user("u2", Some("u2@example.com"), &[]),
        ],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture_with(seed);
    let results = delete(&fixture, &["u2", "u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    assert_eq!(
        results
            .iter()
            .map(|result| result.user_id.as_str())
            .collect::<Vec<&str>>(),
        ["u2", "u1"]
    );
    assert_eq!(
        matching(&events(&fixture), "users-delete"),
        ["users-delete:u1,u2"]
    );
}

#[tokio::test]
async fn team_array_membership_union() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &["t1"])],
        teams: vec![team("t1", &["u1"]), team("t2", &["u1"])],
        team_memberships: vec![membership("u1", "t2")],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture_with(seed);
    delete(&fixture, &["u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    assert_eq!(matching(&events(&fixture), "lock:"), ["lock:t1", "lock:t2"]);
}

#[tokio::test]
async fn no_candidates_no_transaction() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &[])],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture_with(seed);
    let results = delete(&fixture, &["ghost"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    assert_eq!(successes(&results), [false]);
    assert!(matching(&events(&fixture), "begin").is_empty());
}

#[tokio::test]
async fn sorted_team_locks() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &["t3", "t1", "t2"])],
        teams: vec![
            team("t3", &["u1"]),
            team("t1", &["u1"]),
            team("t2", &["u1"]),
        ],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture_with(seed);
    delete(&fixture, &["u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    assert_eq!(
        matching(&events(&fixture), "lock:"),
        ["lock:t1", "lock:t2", "lock:t3"]
    );
}

#[tokio::test]
async fn stale_team_skipped() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &["t1", "gone"])],
        teams: vec![team("t1", &["u1"])],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture_with(seed);
    let results = delete(&fixture, &["u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    assert_eq!(teams_removed(&results), [vec!["t1".to_owned()]]);
    assert_eq!(matching(&events(&fixture), "lock:"), ["lock:t1"]);
    assert_eq!(
        matching(&events(&fixture), "teams-read"),
        ["teams-read:gone,t1"]
    );
}

#[tokio::test]
async fn team_disappears_rolls_back() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &["t1"])],
        teams: vec![team("t1", &["u1"])],
        gone_rosters: BTreeSet::from(["t1".to_owned()]),
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture_with(seed);
    let results = delete(&fixture, &["u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    assert_eq!(
        details(&results),
        [Some(
            "Failed to delete user: Team id=t1 does not exist in db".to_owned()
        )]
    );
    assert_eq!(matching(&events(&fixture), "rollback"), ["rollback"]);
    assert!(matching(&events(&fixture), "commit").is_empty());
}

#[tokio::test]
async fn roster_only_reference_not_scanned() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &["t1"])],
        teams: vec![team("t1", &["u1", "u9"])],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture_with(seed);
    delete(&fixture, &["u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    assert_eq!(
        matching(&events(&fixture), "membership-delete"),
        ["membership-delete:t1:u1"]
    );
    assert!(events(&fixture).iter().all(|event| !event.contains("u9")));
}

#[tokio::test]
async fn delete_order_and_invitation_references() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &[])],
        user_tokens: vec![key("k1", "u1", None)],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture_with(seed);
    delete(&fixture, &["u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    let events = events(&fixture);
    assert!(position(&events, "archive:k1:") < position(&events, "tokens-delete:u1"));
    assert!(position(&events, "tokens-delete:u1") < position(&events, "invitations-delete:u1"));
    assert!(
        position(&events, "invitations-delete:u1") < position(&events, "org-memberships-delete:u1")
    );
    assert!(
        position(&events, "org-memberships-delete:u1")
            < position(&events, "team-memberships-delete:u1")
    );
    assert!(position(&events, "team-memberships-delete:u1") < position(&events, "users-delete:u1"));
}

#[tokio::test]
async fn no_keys_skip_archive() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &[])],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture_with(seed);
    delete(&fixture, &["u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    assert!(matching(&events(&fixture), "archive").is_empty());
    assert!(matching(&events(&fixture), "jwt").is_empty());
    assert!(matching(&events(&fixture), "key-audit").is_empty());
}

#[tokio::test]
async fn jwt_snapshot_outer_client() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &[])],
        user_tokens: vec![key("k1", "u1", None)],
        jwt_mappings: vec![jwt_mapping("k1", "sub", "one")],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture_with(seed);
    delete(&fixture, &["u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    let events = events(&fixture);
    assert_eq!(matching(&events, "jwt"), ["jwt:k1"]);
    assert!(position(&events, "begin") < position(&events, "jwt:k1"));
    assert!(position(&events, "jwt:k1") < position(&events, "archive:k1:"));
    assert_eq!(
        matching(&events, "broadcast:jwt_key_mapping:"),
        ["broadcast:jwt_key_mapping:https://issuer.example:sub:one"]
    );
}

#[tokio::test]
async fn archive_failure_rolls_back() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &["t1"])],
        teams: vec![team("t1", &["u1"])],
        team_tokens: vec![key("k1", "u1", Some("t1"))],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = failing(seed, &[FailurePoint::Archive]);
    let results = delete(&fixture, &["u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    assert_eq!(
        details(&results),
        [Some(
            "Failed to delete user: the stored row selected by the bulk removal is missing"
                .to_owned()
        )]
    );
    assert_eq!(matching(&events(&fixture), "rollback"), ["rollback"]);
    assert!(matching(&events(&fixture), "commit").is_empty());
}

#[tokio::test]
async fn user_delete_failure_rolls_back() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &["t1"])],
        teams: vec![team("t1", &["u1"])],
        team_tokens: vec![key("k1", "u1", Some("t1"))],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = failing(seed, &[FailurePoint::UserDelete]);
    let results = delete(&fixture, &["u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    assert_eq!(successes(&results), [false]);
    assert_eq!(matching(&events(&fixture), "rollback"), ["rollback"]);
    assert!(matching(&events(&fixture), "users-delete").is_empty());
}

#[tokio::test]
async fn combined_key_order() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &["t2", "t1"])],
        teams: vec![team("t1", &["u1"]), team("t2", &["u1"])],
        user_tokens: vec![key("k3", "u1", None)],
        team_tokens: vec![key("k2", "u1", Some("t2")), key("k1", "u1", Some("t1"))],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture_with(seed);
    delete(&fixture, &["u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    assert_eq!(
        matching(&events(&fixture), "cache-delete"),
        ["cache-delete:k3", "cache-delete:k1", "cache-delete:k2"]
    );
}

#[tokio::test]
async fn token_projection_duplicates() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &["t1"])],
        teams: vec![team("t1", &["u1"])],
        team_tokens: vec![key("k1", "u1", Some("t1"))],
        user_tokens: vec![key("k1", "u1", Some("t1"))],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture_with(seed);
    delete(&fixture, &["u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    assert_eq!(
        matching(&events(&fixture), "cache-delete"),
        ["cache-delete:k1", "cache-delete:k1"]
    );
    assert_eq!(
        matching(&events(&fixture), "key-audit"),
        ["key-audit:k1:", "key-audit:k1:"]
    );
}

#[tokio::test]
async fn transaction_error_per_candidate() {
    let seed = MemorySeed {
        users: vec![
            user("u1", Some("u1@example.com"), &[]),
            user("u2", Some("u2@example.com"), &[]),
        ],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = failing(seed, &[FailurePoint::UserDelete]);
    let results = delete(&fixture, &["u1", "u2"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    assert_eq!(details(&results)[0], details(&results)[1]);
    assert_eq!(
        emails(&results),
        [
            Some("u1@example.com".to_owned()),
            Some("u2@example.com".to_owned())
        ]
    );
    assert_eq!(
        teams_removed(&results),
        [Vec::<String>::new(), Vec::<String>::new()]
    );
}

#[tokio::test]
async fn error_detail_shapes() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &[])],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture_with(seed);
    let results = delete(
        &fixture,
        &["ghost", "u1", "u1"],
        &proxy_admin(),
        &change(None, None),
    )
    .await
    .unwrap();
    assert_eq!(
        details(&results),
        [
            Some("User id=ghost not found".to_owned()),
            None,
            Some("Duplicate user_id in request: u1".to_owned())
        ]
    );
    assert_eq!(
        emails(&results),
        [None, Some("u1@example.com".to_owned()), None]
    );
}

#[tokio::test]
async fn postcommit_effect_order() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &["t1"])],
        teams: vec![team("t1", &["u1"])],
        team_tokens: vec![key("k1", "u1", Some("t1"))],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture_with(seed);
    delete(&fixture, &["u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    let events = events(&fixture);
    assert!(position(&events, "commit") < position(&events, "key-audit:k1:"));
    assert!(position(&events, "key-audit:k1:") < position(&events, "cache-delete:k1"));
    assert!(position(&events, "cache-delete:k1") < position(&events, "broadcast:u1"));
    assert!(position(&events, "broadcast:u1") < position(&events, "user-audit:u1:deleted::"));
}

#[tokio::test]
async fn postcommit_key_audit_failure() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &[])],
        user_tokens: vec![key("k1", "u1", None)],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = failing(seed, &[FailurePoint::KeyAudit]);
    let error = delete(&fixture, &["u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("missing"));
    assert!(matching(&events(&fixture), "cache-delete").is_empty());
}

#[test]
fn deleted_audit_error_keeps_its_typed_cause() {
    let row = serde_json::from_str::<u8>("x").unwrap_err();
    let encoded = UserBatchError::from(DeletedAuditError::Row(row));
    let audited = UserBatchError::from(DeletedAuditError::Audit(AuditRecordError::NotAnObject));
    assert!(matches!(encoded, UserBatchError::Encode(_)));
    assert!(matches!(audited, UserBatchError::Audit(_)));
}

#[tokio::test]
async fn postcommit_cache_failure() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &[])],
        user_tokens: vec![key("k1", "u1", None)],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = failing(seed, &[FailurePoint::CacheDelete]);
    let error = delete(&fixture, &["u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("invalidation"));
    assert!(matching(&events(&fixture), "broadcast").is_empty());
    assert!(matching(&events(&fixture), "user-audit").is_empty());
}

#[tokio::test]
async fn audit_concurrency_ten() {
    let seed = MemorySeed {
        users: (0_usize..12_usize)
            .map(|index| user(&format!("u{index}"), Some("u@example.com"), &[]))
            .collect(),
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture_with(seed);
    let ids: Vec<String> = (0_usize..12_usize)
        .map(|index| format!("u{index}"))
        .collect();
    let borrowed: Vec<&str> = ids.iter().map(String::as_str).collect();
    delete(&fixture, &borrowed, &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    assert_eq!(
        fixture.user_audit.peak.load(Ordering::SeqCst),
        AUDIT_LOG_CONCURRENCY
    );
    assert_eq!(matching(&events(&fixture), "user-audit").len(), 12);
}

#[tokio::test]
async fn user_audit_warning_preserves_success() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &[])],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture(seed, BTreeSet::new(), Some("u1".to_owned()));
    let results = delete(&fixture, &["u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    assert_eq!(successes(&results), [true]);
    assert_eq!(
        matching(&events(&fixture), "user-audit"),
        ["user-audit:u1:deleted::"]
    );
}

#[tokio::test]
async fn duplicates_after_failed_first() {
    let fixture = fixture_with(MemorySeed::default());
    let results = delete(
        &fixture,
        &["ghost", "ghost"],
        &proxy_admin(),
        &change(None, None),
    )
    .await
    .unwrap();
    assert_eq!(
        details(&results),
        [
            Some("User id=ghost not found".to_owned()),
            Some("Duplicate user_id in request: ghost".to_owned())
        ]
    );
}

#[tokio::test]
async fn precheck_failure_nulls() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &[])],
        org_memberships: vec![grant("admin", "org1", "org_admin")],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture_with(seed);
    let caller = auth(&[("user_id", "admin"), ("user_role", "internal_user")]);
    let results = delete(&fixture, &["u1", "u1"], &caller, &change(None, None))
        .await
        .unwrap();
    assert_eq!(emails(&results), [None, None]);
    assert_eq!(
        teams_removed(&results),
        [Vec::<String>::new(), Vec::<String>::new()]
    );
    assert_eq!(successes(&results), [false, false]);
}

#[tokio::test]
async fn transaction_failure_email() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &[])],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = failing(seed, &[FailurePoint::UserDelete]);
    let results = delete(&fixture, &["u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    assert_eq!(emails(&results), [Some("u1@example.com".to_owned())]);
    assert_eq!(teams_removed(&results), [Vec::<String>::new()]);
}

#[tokio::test]
async fn success_removed_team_order() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &["t2", "t1"])],
        teams: vec![team("t2", &["u1"]), team("t1", &["u1"])],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture_with(seed);
    let results = delete(&fixture, &["u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    assert_eq!(
        teams_removed(&results),
        [vec!["t1".to_owned(), "t2".to_owned()]]
    );
}

#[tokio::test]
async fn caller_admin_orgs_come_from_the_callers_admin_rows() {
    let seed = MemorySeed {
        org_memberships: vec![
            grant("admin", "org1", "org_admin"),
            grant("admin", "", "org_admin"),
            grant("other", "org2", "org_admin"),
            grant("u1", "org1", "internal_user"),
        ],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture_with(seed);
    let caller = RemovalCaller::from_auth(&auth(&[
        ("user_id", "admin"),
        ("user_role", "internal_user"),
    ]))
    .unwrap();
    let organization_ids = caller_admin_org_ids(&fixture.database, &caller)
        .await
        .unwrap();
    assert_eq!(organization_ids, BTreeSet::from(["org1".to_owned()]));
}

#[tokio::test]
async fn empty_target_org_grants_are_ignored() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &[])],
        org_memberships: vec![
            grant("admin", "org1", "org_admin"),
            grant("u1", "org1", "internal_user"),
            grant("u1", "", "internal_user"),
        ],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture_with(seed);
    let caller = auth(&[("user_id", "admin"), ("user_role", "internal_user")]);
    let results = delete(&fixture, &["u1"], &caller, &change(None, None))
        .await
        .unwrap();
    assert_eq!(successes(&results), [true]);
}

#[test]
fn user_row_dump_drops_null_fields() {
    let dump = user_row_dump(&user_with_permission("u1")).unwrap();
    assert!(
        !dump.contains("null"),
        "the audit row keeps no null field: {dump}"
    );
    assert!(
        dump.contains("\"object_permission_id\":\"perm-1\""),
        "{dump}"
    );
    assert!(
        dump.contains("\"mcp_access_groups\":[\"group-a\"]"),
        "{dump}"
    );
}

#[tokio::test]
async fn removal_user_read_matches_email_only_requests() {
    let seed = MemorySeed {
        users: vec![user("u1", Some("u1@example.com"), &[])],
        // ast-grep-ignore: no-default-struct-update - the test seeds only the rows it reads
        ..MemorySeed::default()
    };
    let fixture = fixture_with(seed);
    let tables: &dyn RemovalTables = &fixture.database;
    let rows = tables
        .users(&[], &["u1@example.com".to_owned()])
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
}

#[tokio::test]
async fn jwt_filter_lookup_finds_nothing() {
    let fixture = fixture_with(MemorySeed::default());
    let filter = JwtMappingFilter {
        claim_name: "sub".to_owned(),
        claim_value: "one".to_owned(),
        issuer: "https://issuer.example".to_owned(),
        active: true,
    };
    let mapping = fixture.jwt.find_active_mapping(&filter).await.unwrap();
    assert_eq!(mapping, None);
}

#[tokio::test]
async fn audit_failure_only_for_the_named_user() {
    let fixture = fixture(
        MemorySeed::default(),
        BTreeSet::new(),
        Some("u1".to_owned()),
    );
    let identity = admin_identity();
    let failing = user("u1", Some("u1@example.com"), &[]);
    let passing = user("u2", Some("u2@example.com"), &[]);
    fixture
        .user_audit
        .create_deleted_user_audit(&failing, &identity, None, None)
        .await
        .unwrap_err();
    fixture
        .user_audit
        .create_deleted_user_audit(&passing, &identity, None, None)
        .await
        .unwrap();
}

#[test]
fn key_deleted_audit_reaches_the_scheduler() {
    let scheduler = Arc::new(RecordingKeyScheduler::default());
    let audit = key_audit(Arc::clone(&scheduler));
    let adapter = KeyEventDeletedAudit { audit: &audit };
    adapter
        .schedule_deleted(
            &[key("k1", "u1", None)],
            &key_event_caller(),
            Some("admin-changed"),
        )
        .unwrap();
    let records = scheduler.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].object_id, "k1");
    assert_eq!(records[0].action, AuditAction::Deleted);
    assert_eq!(records[0].table_name, AuditTable::Key);
    assert_eq!(records[0].changed_by.as_deref(), Some("admin-changed"));
}

const ROSTER_U1: &str = r#"[{"user_id":"u1","role":"user"}]"#;

async fn seed_batch(harness: &PostgresHarness) {
    harness.exec(INSERT_BUDGET, &[&"org1"]).await;
    harness.exec(INSERT_ORG, &[&"org1"]).await;
    harness.exec(INSERT_TEAM, &[&"t1", &ROSTER_U1]).await;
    harness
        .exec(
            INSERT_USER,
            &[&"u1", &Some("u1@example.com"), &vec!["t1".to_owned()]],
        )
        .await;
    harness
        .exec(
            INSERT_USER,
            &[&"admin", &Some("admin@example.com"), &Vec::<String>::new()],
        )
        .await;
    harness.exec(INSERT_TEAM_MEMBERSHIP, &[&"u1", &"t1"]).await;
    harness.exec(INSERT_KEY, &[&"k1", &"u1", &Some("t1")]).await;
    harness
        .exec(INSERT_KEY, &[&"k2", &"u1", &None::<String>])
        .await;
    harness.exec(INSERT_INVITATION, &[&"i1", &"u1"]).await;
    harness
        .exec(INSERT_ORG_MEMBERSHIP, &[&"u1", &"org1", &"internal_user"])
        .await;
    harness
        .exec(INSERT_ORG_MEMBERSHIP, &[&"admin", &"org1", &"org_admin"])
        .await;
}

async fn open_seeded_harness() -> PostgresHarness {
    let harness = PostgresHarness::open().await;
    seed_batch(&harness).await;
    harness
}

fn admin_identity() -> CallerIdentity {
    CallerIdentity {
        user_id: Some("admin".to_owned()),
        api_key: None,
        metadata: None,
        team_metadata: None,
    }
}

fn assert_pinned_deletion(deletion: &UserBatchDeletion) {
    assert_eq!(deletion.deleted_key_tokens(), ["k2", "k1"]);
    assert_eq!(
        deletion.removals.keys().cloned().collect::<Vec<String>>(),
        ["t1"]
    );
    assert_eq!(
        deletion.removals["t1"]
            .removed
            .iter()
            .cloned()
            .collect::<Vec<String>>(),
        ["u1"]
    );
    assert_eq!(
        deletion.jwt_mapping_cache_keys,
        [
            "jwt_key_mapping:https://issuer.example:sub:k2",
            "jwt_key_mapping:https://issuer.example:sub:k1"
        ]
    );
}

async fn assert_pinned_counts(harness: &PostgresHarness) {
    assert_eq!(harness.count(COUNT_USERS).await, 1);
    assert_eq!(harness.count(COUNT_KEYS).await, 0);
    assert_eq!(harness.count(COUNT_ARCHIVED).await, 2);
    assert_eq!(harness.count(COUNT_INVITATIONS).await, 0);
    assert_eq!(harness.count(COUNT_ORG_MEMBERSHIPS).await, 1);
    assert_eq!(harness.count(COUNT_TEAM_MEMBERSHIPS).await, 0);
    assert_eq!(harness.text(SELECT_ROSTER, &[&"t1"]).await, "[]");
}

#[tokio::test]
async fn postgres_pinned_rows() {
    let harness = open_seeded_harness().await;
    let clock = SystemArchiveClock;
    let batch = PostgresUserBatch {
        store: &harness.store,
        clock: &clock,
        timeout: BATCH_TX_TIMEOUT,
    };
    let ids = vec!["u1".to_owned()];
    let admin_orgs = batch
        .org_admin_org_ids(&OrgAdminFilter {
            user_id: "admin",
            user_role: "org_admin",
        })
        .await
        .unwrap();
    assert_eq!(admin_orgs, ["org1"]);
    let target_orgs = batch.target_org_memberships(&ids).await.unwrap();
    assert_eq!(target_orgs.len(), 1);
    assert_eq!(target_orgs[0].organization_id.as_str(), "org1");
    let users = batch.users_by_ids(&ids).await.unwrap();
    assert_eq!(users.len(), 1);
    assert_eq!(users[0].user_email.as_deref(), Some("u1@example.com"));
    assert_eq!(users[0].teams, ["t1"]);
    let memberships = batch.team_memberships(&ids).await.unwrap();
    assert_eq!(memberships.len(), 1);
    let teams_of = teams_of(&users, &memberships);
    assert_eq!(teams_of.get("u1").map(BTreeSet::len), Some(1));
    let identity = admin_identity();
    let request = BatchRequest {
        users: &users,
        teams_of: &teams_of,
        caller: &identity,
        changed_by: Some("admin-changed"),
        jwt: &StaticJwt,
    };
    let deletion = batch.delete_batch(&request).await.unwrap();
    assert_pinned_deletion(&deletion);
    assert_pinned_counts(&harness).await;
    harness.close().await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    let harness = PostgresHarness::open().await;
    seed_batch(&harness).await;
    harness.exec(INSERT_FAILURE, &[&"user-delete"]).await;
    let clock = SystemArchiveClock;
    let batch = PostgresUserBatch {
        store: &harness.store,
        clock: &clock,
        timeout: BATCH_TX_TIMEOUT,
    };
    let ids = vec!["u1".to_owned()];
    let users = batch.users_by_ids(&ids).await.unwrap();
    let memberships = batch.team_memberships(&ids).await.unwrap();
    let teams_of = teams_of(&users, &memberships);
    let identity = admin_identity();
    let request = BatchRequest {
        users: &users,
        teams_of: &teams_of,
        caller: &identity,
        changed_by: None,
        jwt: &StaticJwt,
    };
    let failure = batch.delete_batch(&request).await.unwrap_err();
    assert!(!failure.error_message().is_empty());
    assert_eq!(harness.count(COUNT_USERS).await, 2);
    assert_eq!(harness.count(COUNT_KEYS).await, 2);
    assert_eq!(harness.count(COUNT_ARCHIVED).await, 0);
    assert_eq!(harness.count(COUNT_INVITATIONS).await, 1);
    assert_eq!(harness.count(COUNT_ORG_MEMBERSHIPS).await, 2);
    assert_eq!(harness.count(COUNT_TEAM_MEMBERSHIPS).await, 1);
    assert_eq!(harness.text(SELECT_ROSTER, &[&"t1"]).await, ROSTER_U1);
    harness.close().await;
}
