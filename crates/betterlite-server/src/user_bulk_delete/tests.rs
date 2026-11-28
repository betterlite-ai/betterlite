#![cfg(test)]

mod postgres_support;
mod support;

use std::collections::BTreeSet;
use std::sync::atomic::Ordering;

use crate::audit_events::identity::CallerIdentity;
use crate::bulk_team_removal::postgres::BATCH_TX_TIMEOUT;
use crate::key_archive::clock::SystemArchiveClock;
use crate::user_bulk_delete::audit::AUDIT_LOG_CONCURRENCY;
use crate::user_bulk_delete::fixtures::fixture;
use crate::user_bulk_delete::fixtures::memory::{FailurePoint, MemorySeed};
use crate::user_bulk_delete::postgres::PostgresUserBatch;
use crate::user_bulk_delete::preflight::teams_of;
use crate::user_bulk_delete::session::{BatchRequest, UserBatchSession};
use crate::user_bulk_delete::tables::UserBatchDeletion;
use postgres_support::{
    COUNT_ARCHIVED, COUNT_INVITATIONS, COUNT_KEYS, COUNT_ORG_MEMBERSHIPS, COUNT_TEAM_MEMBERSHIPS,
    COUNT_USERS, INSERT_FAILURE, INSERT_INVITATION, INSERT_KEY, INSERT_ORG_MEMBERSHIP, INSERT_TEAM,
    INSERT_TEAM_MEMBERSHIP, INSERT_USER, PostgresHarness, SELECT_ROSTER, StaticJwt,
};

use support::{
    auth, change, delete, details, emails, events, failing, fixture_with, grant, jwt_mapping, key,
    matching, membership, position, problem, proxy_admin, successes, team, teams_removed, user,
};

#[tokio::test]
async fn proxy_admin_skips_org_lookup() {
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &[])];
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
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &[])];
    seed.org_memberships = vec![
        grant("admin", "org1", "org_admin"),
        grant("u1", "org1", "internal_user"),
    ];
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
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &[])];
    seed.org_memberships = vec![
        grant("admin", "org1", "org_admin"),
        grant("u1", "org1", "internal_user"),
        grant("u1", "org2", "internal_user"),
    ];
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
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &[])];
    seed.org_memberships = vec![grant("admin", "org1", "org_admin")];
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
    let mut seed = MemorySeed::default();
    seed.users = vec![
        user("u1", Some("u1@example.com"), &[]),
        user("u2", Some("u2@example.com"), &[]),
    ];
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
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &["t1"])];
    seed.teams = vec![team("t1", &["u1"]), team("t2", &["u1"])];
    seed.team_memberships = vec![membership("u1", "t2")];
    let fixture = fixture_with(seed);
    delete(&fixture, &["u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    assert_eq!(matching(&events(&fixture), "lock:"), ["lock:t1", "lock:t2"]);
}

#[tokio::test]
async fn no_candidates_no_transaction() {
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &[])];
    let fixture = fixture_with(seed);
    let results = delete(&fixture, &["ghost"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    assert_eq!(successes(&results), [false]);
    assert!(matching(&events(&fixture), "begin").is_empty());
}

#[tokio::test]
async fn sorted_team_locks() {
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &["t3", "t1", "t2"])];
    seed.teams = vec![
        team("t3", &["u1"]),
        team("t1", &["u1"]),
        team("t2", &["u1"]),
    ];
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
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &["t1", "gone"])];
    seed.teams = vec![team("t1", &["u1"])];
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
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &["t1"])];
    seed.teams = vec![team("t1", &["u1"])];
    seed.gone_rosters = BTreeSet::from(["t1".to_owned()]);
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
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &["t1"])];
    seed.teams = vec![team("t1", &["u1", "u9"])];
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
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &[])];
    seed.user_tokens = vec![key("k1", "u1", None)];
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
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &[])];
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
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &[])];
    seed.user_tokens = vec![key("k1", "u1", None)];
    seed.jwt_mappings = vec![jwt_mapping("k1", "sub", "one")];
    let fixture = fixture_with(seed);
    delete(&fixture, &["u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    let events = events(&fixture);
    assert_eq!(matching(&events, "jwt"), ["jwt:k1"]);
    assert!(position(&events, "begin") < position(&events, "jwt:k1"));
    assert!(position(&events, "jwt:k1") < position(&events, "archive:k1:"));
}

#[tokio::test]
async fn archive_failure_rolls_back() {
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &["t1"])];
    seed.teams = vec![team("t1", &["u1"])];
    seed.team_tokens = vec![key("k1", "u1", Some("t1"))];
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
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &["t1"])];
    seed.teams = vec![team("t1", &["u1"])];
    seed.team_tokens = vec![key("k1", "u1", Some("t1"))];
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
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &["t2", "t1"])];
    seed.teams = vec![team("t1", &["u1"]), team("t2", &["u1"])];
    seed.user_tokens = vec![key("k3", "u1", None)];
    seed.team_tokens = vec![key("k2", "u1", Some("t2")), key("k1", "u1", Some("t1"))];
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
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &["t1"])];
    seed.teams = vec![team("t1", &["u1"])];
    seed.team_tokens = vec![key("k1", "u1", Some("t1"))];
    seed.user_tokens = vec![key("k1", "u1", Some("t1"))];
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
    let mut seed = MemorySeed::default();
    seed.users = vec![
        user("u1", Some("u1@example.com"), &[]),
        user("u2", Some("u2@example.com"), &[]),
    ];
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
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &[])];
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
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &["t1"])];
    seed.teams = vec![team("t1", &["u1"])];
    seed.team_tokens = vec![key("k1", "u1", Some("t1"))];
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
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &[])];
    seed.user_tokens = vec![key("k1", "u1", None)];
    let fixture = failing(seed, &[FailurePoint::KeyAudit]);
    let error = delete(&fixture, &["u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("missing"));
    assert!(matching(&events(&fixture), "cache-delete").is_empty());
}

#[tokio::test]
async fn postcommit_cache_failure() {
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &[])];
    seed.user_tokens = vec![key("k1", "u1", None)];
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
    let mut seed = MemorySeed::default();
    seed.users = (0..12)
        .map(|index| user(&format!("u{index}"), Some("u@example.com"), &[]))
        .collect();
    let fixture = fixture_with(seed);
    let ids: Vec<String> = (0..12).map(|index| format!("u{index}")).collect();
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
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &[])];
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
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &[])];
    seed.org_memberships = vec![grant("admin", "org1", "org_admin")];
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
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &[])];
    let fixture = failing(seed, &[FailurePoint::UserDelete]);
    let results = delete(&fixture, &["u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    assert_eq!(emails(&results), [Some("u1@example.com".to_owned())]);
    assert_eq!(teams_removed(&results), [Vec::<String>::new()]);
}

#[tokio::test]
async fn success_removed_team_order() {
    let mut seed = MemorySeed::default();
    seed.users = vec![user("u1", Some("u1@example.com"), &["t2", "t1"])];
    seed.teams = vec![team("t2", &["u1"]), team("t1", &["u1"])];
    let fixture = fixture_with(seed);
    let results = delete(&fixture, &["u1"], &proxy_admin(), &change(None, None))
        .await
        .unwrap();
    assert_eq!(
        teams_removed(&results),
        [vec!["t1".to_owned(), "t2".to_owned()]]
    );
}

const ROSTER_U1: &str = r#"[{"user_id":"u1","role":"user"}]"#;

async fn seed_batch(harness: &PostgresHarness) {
    harness.exec(INSERT_TEAM, &[&"t1", &ROSTER_U1]).await;
    harness
        .exec(
            INSERT_USER,
            &[&"u1", &Some("u1@example.com"), &vec!["t1".to_owned()]],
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
    assert_eq!(harness.count(COUNT_USERS).await, 0);
    assert_eq!(harness.count(COUNT_KEYS).await, 0);
    assert_eq!(harness.count(COUNT_ARCHIVED).await, 2);
    assert_eq!(harness.count(COUNT_INVITATIONS).await, 0);
    assert_eq!(harness.count(COUNT_ORG_MEMBERSHIPS).await, 0);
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
    assert_eq!(harness.count(COUNT_USERS).await, 1);
    assert_eq!(harness.count(COUNT_KEYS).await, 2);
    assert_eq!(harness.count(COUNT_ARCHIVED).await, 0);
    assert_eq!(harness.count(COUNT_INVITATIONS).await, 1);
    assert_eq!(harness.count(COUNT_ORG_MEMBERSHIPS).await, 1);
    assert_eq!(harness.count(COUNT_TEAM_MEMBERSHIPS).await, 1);
    assert_eq!(harness.text(SELECT_ROSTER, &[&"t1"]).await, ROSTER_U1);
    harness.close().await;
}
