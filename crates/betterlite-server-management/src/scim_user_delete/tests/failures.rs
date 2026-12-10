use betterlite_config::sections::settings::JsonValue;
use betterlite_db::database_faults::{ErrorType, is_read_only_transaction_error};
use betterlite_db::postgres_store::session::PostgresStore;

use super::support::{Harness, delete, delete_with};
use crate::scim_user_delete::error::{ScimUserDeleteCaught, ScimUserDeleteError};

#[tokio::test]
async fn an_unknown_user_is_a_failure_with_the_scim_404() {
    let harness = Harness::open().await;
    harness
        .seed_key("key-missing", None, "scim-user-missing")
        .await;

    let error = delete(&harness, "scim-user-missing").await.unwrap_err();

    match error.caught() {
        ScimUserDeleteCaught::Http {
            status_code,
            detail,
        } => {
            assert_eq!(status_code, 404);
            assert_eq!(detail, "User not found with ID: scim-user-missing");
        }
        other => panic!("expected the SCIM 404, got {other:?}"),
    }
    let (blocked, metadata) = harness.key("key-missing").await;
    assert!(blocked.is_none());
    assert!(metadata.get("scim_blocked").is_none());
    assert!(harness.events().is_empty());
    harness.close().await;
}

#[tokio::test]
async fn a_missing_database_is_a_failure_before_any_write() {
    let harness = Harness::open().await;
    harness.seed_user("scim-user-a", None, &[]).await;
    harness.seed_key("key-open", None, "scim-user-a").await;
    let empty = PostgresStore { pool: None };

    let error = delete_with(&harness, &empty, "scim-user-a")
        .await
        .unwrap_err();

    match error.caught() {
        ScimUserDeleteCaught::Http {
            status_code,
            detail,
        } => {
            assert_eq!(status_code, 500);
            assert_eq!(detail, "No database connected");
        }
        other => panic!("expected the no-database 500, got {other:?}"),
    }
    assert!(harness.user_exists("scim-user-a").await);
    let (blocked, metadata) = harness.key("key-open").await;
    assert!(blocked.is_none());
    assert!(metadata.get("scim_blocked").is_none());
    assert!(harness.events().is_empty());
    harness.close().await;
}

#[tokio::test]
async fn a_team_read_failure_leaves_every_team_unwritten() {
    let harness = Harness::open().await;
    harness
        .seed_user("scim-user-a", None, &["team-a", "team-b"])
        .await;
    harness.seed_team("team-a", &["scim-user-a"], "[]").await;
    harness.seed_team("team-b", &[], r#""not-a-roster""#).await;
    harness.seed_key("key-open", None, "scim-user-a").await;

    let error = delete(&harness, "scim-user-a").await.unwrap_err();

    match &error {
        ScimUserDeleteError::TeamRead { team_id, .. } => assert_eq!(team_id.as_str(), "team-b"),
        other => panic!("expected the team read failure, got {other:?}"),
    }
    assert!(matches!(
        error.caught(),
        ScimUserDeleteCaught::Failure { .. }
    ));
    assert_eq!(
        harness.members("team-a").await,
        vec![String::from("scim-user-a")]
    );
    assert!(!harness.updated_at_moved("team-a").await);
    let (blocked, metadata) = harness.key("key-open").await;
    assert!(blocked.is_none());
    assert!(metadata.get("scim_blocked").is_none());
    assert!(harness.user_exists("scim-user-a").await);
    assert!(harness.events().is_empty());
    harness.close().await;
}

#[tokio::test]
async fn a_second_teams_member_delete_failure_keeps_the_first_teams_writes_and_blocks_no_key() {
    let harness = Harness::open().await;
    harness
        .seed_user("scim-user-a", None, &["team-a", "team-b"])
        .await;
    harness
        .seed_team("team-a", &["scim-user-a", "scim-user-b"], "[]")
        .await;
    harness
        .seed_team(
            "team-b",
            &[],
            r#"[{"user_id":"scim-user-a","role":"user"}]"#,
        )
        .await;
    harness.seed_key("key-open", None, "scim-user-a").await;
    harness.fail("team-b").await;

    let error = delete(&harness, "scim-user-a").await.unwrap_err();

    match &error {
        ScimUserDeleteError::MemberDelete { team_id, .. } => assert_eq!(team_id.as_str(), "team-b"),
        other => panic!("expected the roster removal failure, got {other:?}"),
    }
    let ScimUserDeleteCaught::Failure { database_error, .. } = error.caught() else {
        panic!("expected the roster removal failure to be a 500");
    };
    let fault = database_error.expect("the database failure carries its fault");
    assert_eq!(fault.error_type, ErrorType::Prisma);
    assert_eq!(fault.code.as_deref(), Some("P0001"));
    assert_eq!(
        harness.members("team-a").await,
        vec![String::from("scim-user-b")]
    );
    assert!(harness.updated_at_moved("team-a").await);
    assert_eq!(
        harness.roster("team-b").await,
        vec![String::from("scim-user-a")]
    );
    let (blocked, metadata) = harness.key("key-open").await;
    assert!(blocked.is_none());
    assert!(metadata.get("scim_blocked").is_none());
    assert!(harness.user_exists("scim-user-a").await);
    assert!(harness.events().is_empty());
    harness.close().await;
}

#[tokio::test]
async fn an_invitation_delete_failure_keeps_the_blocked_keys() {
    let harness = Harness::open().await;
    harness.seed_user("scim-user-a", None, &[]).await;
    harness
        .seed_invitation("inv-a", "scim-user-a", "scim-user-a", "scim-user-a")
        .await;
    harness.seed_key("key-open", None, "scim-user-a").await;
    harness.fail("invitations").await;

    let error = delete(&harness, "scim-user-a").await.unwrap_err();

    assert!(
        matches!(&error, ScimUserDeleteError::Cleanup { .. }),
        "{error:?}"
    );
    let ScimUserDeleteCaught::Failure { database_error, .. } = error.caught() else {
        panic!("expected the invitation delete failure to be a 500");
    };
    let fault = database_error.expect("the database failure carries its fault");
    assert_eq!(fault.error_type, ErrorType::Prisma);
    assert_eq!(fault.code.as_deref(), Some("P0001"));
    assert_eq!(fault.message, "db error");
    assert!(!is_read_only_transaction_error(&fault));
    let (blocked, metadata) = harness.key("key-open").await;
    assert_eq!(blocked, Some(true));
    assert_eq!(metadata.get("scim_blocked"), Some(&JsonValue::Bool(true)));
    assert!(harness.invitation_exists("inv-a").await);
    assert!(harness.user_exists("scim-user-a").await);
    assert!(harness.events().is_empty());
    harness.close().await;
}

#[tokio::test]
async fn a_user_delete_failure_keeps_the_cleanup_and_skips_the_eviction() {
    let harness = Harness::open().await;
    harness.seed_user("scim-user-a", None, &[]).await;
    harness.seed_team("team-a", &[], "[]").await;
    harness.seed_organization("org-1", "scim-user-a").await;
    harness.seed_membership("team-a", "scim-user-a").await;
    harness
        .seed_invitation("inv-a", "scim-user-a", "scim-user-a", "scim-user-a")
        .await;
    harness.seed_key("key-open", None, "scim-user-a").await;
    harness.fail("user").await;

    let error = delete(&harness, "scim-user-a").await.unwrap_err();

    assert!(
        matches!(&error, ScimUserDeleteError::UserDelete { .. }),
        "{error:?}"
    );
    let ScimUserDeleteCaught::Failure { database_error, .. } = error.caught() else {
        panic!("expected the user delete failure to be a 500");
    };
    let fault = database_error.expect("the database failure carries its fault");
    assert_eq!(fault.error_type, ErrorType::Prisma);
    assert_eq!(fault.code.as_deref(), Some("P0001"));
    assert!(harness.user_exists("scim-user-a").await);
    assert!(!harness.invitation_exists("inv-a").await);
    assert!(!harness.org_membership_exists("scim-user-a").await);
    assert!(!harness.team_membership_exists("scim-user-a").await);
    let (blocked, _metadata) = harness.key("key-open").await;
    assert_eq!(blocked, Some(true));
    assert!(harness.events().is_empty());
    harness.close().await;
}

#[tokio::test]
async fn a_read_only_user_delete_failure_carries_the_writer_recovery_fault() {
    let harness = Harness::open().await;
    harness.seed_user("scim-user-a", None, &[]).await;
    harness.fail("read-only-user").await;

    let error = delete(&harness, "scim-user-a").await.unwrap_err();

    let ScimUserDeleteCaught::Failure { database_error, .. } = error.caught() else {
        panic!("expected the read-only failure to be a 500");
    };
    let fault = database_error.expect("the database failure carries its fault");
    assert!(is_read_only_transaction_error(&fault));
    assert!(harness.user_exists("scim-user-a").await);
    assert!(harness.events().is_empty());
    harness.close().await;
}

#[tokio::test]
async fn a_user_read_database_failure_is_a_500_before_any_write() {
    let harness = Harness::open().await;
    harness.seed_key("key-open", None, "scim-user-a").await;
    harness
        .exec(
            r#"ALTER TABLE "LiteLLM_UserTable" RENAME TO "LiteLLM_UserTable_hidden""#,
            &[],
        )
        .await;

    let error = delete(&harness, "scim-user-a").await.unwrap_err();

    assert!(
        matches!(&error, ScimUserDeleteError::UserRead { .. }),
        "{error:?}"
    );
    let ScimUserDeleteCaught::Failure { database_error, .. } = error.caught() else {
        panic!("expected the user read failure to be a 500");
    };
    let fault = database_error.expect("the database failure carries its fault");
    assert_eq!(fault.error_type, ErrorType::Prisma);
    assert_eq!(fault.code.as_deref(), Some("42P01"));
    let (blocked, metadata) = harness.key("key-open").await;
    assert!(blocked.is_none());
    assert!(metadata.get("scim_blocked").is_none());
    assert!(harness.events().is_empty());
    harness.close().await;
}

#[tokio::test]
async fn a_team_read_database_failure_leaves_every_team_unwritten() {
    let harness = Harness::open().await;
    harness.seed_user("scim-user-a", None, &["team-a"]).await;
    harness.seed_key("key-open", None, "scim-user-a").await;
    harness
        .exec(
            r#"ALTER TABLE "LiteLLM_TeamTable" RENAME TO "LiteLLM_TeamTable_hidden""#,
            &[],
        )
        .await;

    let error = delete(&harness, "scim-user-a").await.unwrap_err();

    match &error {
        ScimUserDeleteError::TeamRead { team_id, .. } => assert_eq!(team_id.as_str(), "team-a"),
        other => panic!("expected the team read failure, got {other:?}"),
    }
    let ScimUserDeleteCaught::Failure { database_error, .. } = error.caught() else {
        panic!("expected the team read failure to be a 500");
    };
    let fault = database_error.expect("the database failure carries its fault");
    assert_eq!(fault.error_type, ErrorType::Prisma);
    assert_eq!(fault.code.as_deref(), Some("42P01"));
    let (blocked, metadata) = harness.key("key-open").await;
    assert!(blocked.is_none());
    assert!(metadata.get("scim_blocked").is_none());
    assert!(harness.user_exists("scim-user-a").await);
    assert!(harness.events().is_empty());
    harness.close().await;
}

#[tokio::test]
async fn a_legacy_members_write_failure_keeps_the_roster_untouched() {
    let harness = Harness::open().await;
    harness.seed_user("scim-user-a", None, &["team-b"]).await;
    harness.seed_team("team-b", &["scim-user-a"], "[]").await;
    harness.seed_key("key-open", None, "scim-user-a").await;
    harness.fail("team-b").await;

    let error = delete(&harness, "scim-user-a").await.unwrap_err();

    match &error {
        ScimUserDeleteError::LegacyMembers { team_id, .. } => {
            assert_eq!(team_id.as_str(), "team-b");
        }
        other => panic!("expected the legacy members failure, got {other:?}"),
    }
    let ScimUserDeleteCaught::Failure { database_error, .. } = error.caught() else {
        panic!("expected the legacy members failure to be a 500");
    };
    let fault = database_error.expect("the database failure carries its fault");
    assert_eq!(fault.error_type, ErrorType::Prisma);
    assert_eq!(fault.code.as_deref(), Some("P0001"));
    assert_eq!(fault.message, "db error");
    assert_eq!(
        harness.members("team-b").await,
        vec![String::from("scim-user-a")]
    );
    assert!(harness.roster("team-b").await.is_empty());
    assert!(!harness.updated_at_moved("team-b").await);
    let (blocked, metadata) = harness.key("key-open").await;
    assert!(blocked.is_none());
    assert!(metadata.get("scim_blocked").is_none());
    assert!(harness.user_exists("scim-user-a").await);
    assert!(harness.events().is_empty());
    harness.close().await;
}

#[tokio::test]
async fn a_key_block_database_failure_keeps_the_user_and_its_key_unblocked() {
    let harness = Harness::open().await;
    harness.seed_user("scim-user-a", None, &[]).await;
    harness.seed_key("key-open", None, "scim-user-a").await;
    harness.fail("key-block").await;

    let error = delete(&harness, "scim-user-a").await.unwrap_err();

    assert!(
        matches!(&error, ScimUserDeleteError::KeyBlock { .. }),
        "{error:?}"
    );
    let ScimUserDeleteCaught::Failure { database_error, .. } = error.caught() else {
        panic!("expected the key block failure to be a 500");
    };
    let fault = database_error.expect("the database failure carries its fault");
    assert_eq!(fault.error_type, ErrorType::Prisma);
    assert_eq!(fault.code.as_deref(), Some("P0001"));
    assert_eq!(fault.message, "db error");
    assert!(!is_read_only_transaction_error(&fault));
    let (blocked, metadata) = harness.key("key-open").await;
    assert!(blocked.is_none());
    assert!(metadata.get("scim_blocked").is_none());
    assert!(harness.user_exists("scim-user-a").await);
    assert!(harness.events().is_empty());
    harness.close().await;
}

#[tokio::test]
async fn a_key_block_connection_failure_is_a_connect_500() {
    let harness = Harness::open().await;
    harness.seed_user("scim-user-a", None, &[]).await;
    harness.seed_key("key-open", None, "scim-user-a").await;
    harness.fail("key-connection").await;

    let error = delete(&harness, "scim-user-a").await.unwrap_err();

    assert!(
        matches!(&error, ScimUserDeleteError::KeyBlock { .. }),
        "{error:?}"
    );
    let ScimUserDeleteCaught::Failure { database_error, .. } = error.caught() else {
        panic!("expected the key block connection failure to be a 500");
    };
    let fault = database_error.expect("the database failure carries its fault");
    assert_eq!(fault.error_type, ErrorType::Connect);
    assert_eq!(fault.code.as_deref(), Some("08006"));
    assert_eq!(fault.message, "db error");
    let (blocked, metadata) = harness.key("key-open").await;
    assert!(blocked.is_none());
    assert!(metadata.get("scim_blocked").is_none());
    assert!(harness.user_exists("scim-user-a").await);
    assert!(harness.events().is_empty());
    harness.close().await;
}
