use betterlite_config::sections::settings::JsonValue;
use tracing::Level;

use super::support::{Harness, capture, delete};
use crate::scim_user_delete::user_row::delete_user_row;

#[tokio::test]
async fn the_user_leaves_every_named_team_and_missing_team_ids_are_skipped() {
    let harness = Harness::open().await;
    harness.seed_roster().await;

    delete(&harness, "scim-user-a").await.unwrap();

    assert_eq!(
        harness.members("team-legacy").await,
        vec![String::from("scim-user-b")]
    );
    assert!(harness.updated_at_moved("team-legacy").await);
    assert_eq!(
        harness.roster("team-roster").await,
        vec![String::from("scim-user-b")]
    );
    assert!(harness.members("team-both").await.is_empty());
    assert!(harness.roster("team-both").await.is_empty());
    assert_eq!(
        harness.roster("team-email").await,
        vec![String::from("scim-user-a@example.com")]
    );
    assert!(!harness.updated_at_moved("team-email").await);
    assert!(!harness.team_membership_exists("scim-user-a").await);
    assert!(harness.archived("key-roster").await);
    assert!(!harness.verification_key_exists("key-roster").await);
    let (blocked_outside, metadata_outside) = harness.key("key-blocked").await;
    assert_eq!(blocked_outside, Some(true));
    assert_eq!(
        metadata_outside.get("scim_blocked"),
        Some(&JsonValue::Bool(true))
    );
    let (blocked_admin, metadata_admin) = harness.key("key-admin").await;
    assert_eq!(blocked_admin, Some(true));
    assert_eq!(
        metadata_admin.get("reason"),
        Some(&JsonValue::String(String::from("admin")))
    );
    assert!(metadata_admin.get("scim_blocked").is_none());
    assert!(!harness.user_exists("scim-user-a").await);
    assert!(harness.user_exists("scim-user-b").await);
    assert_eq!(
        harness.events(),
        vec![
            String::from("evict:scim-user-a"),
            String::from(r#"publish:{"cache_key":"scim-user-a"}"#),
        ]
    );
    harness.close().await;
}

#[tokio::test]
async fn the_referencing_rows_go_before_the_user_row() {
    let harness = Harness::open().await;
    harness.seed_user("scim-user-a", None, &[]).await;
    harness.seed_user("scim-user-b", None, &[]).await;
    harness.seed_team("team-a", &[], "[]").await;
    harness.seed_organization("org-1", "scim-user-a").await;
    harness.seed_membership("team-a", "scim-user-a").await;
    harness
        .seed_invitation("inv-a", "scim-user-a", "scim-user-b", "scim-user-b")
        .await;
    harness
        .seed_invitation("inv-b", "scim-user-b", "scim-user-a", "scim-user-b")
        .await;
    harness
        .seed_invitation("inv-c", "scim-user-b", "scim-user-b", "scim-user-a")
        .await;

    delete(&harness, "scim-user-a").await.unwrap();

    assert!(!harness.user_exists("scim-user-a").await);
    assert!(harness.user_exists("scim-user-b").await);
    assert!(!harness.invitation_exists("inv-a").await);
    assert!(!harness.invitation_exists("inv-b").await);
    assert!(!harness.invitation_exists("inv-c").await);
    assert!(!harness.org_membership_exists("scim-user-a").await);
    assert!(!harness.team_membership_exists("scim-user-a").await);
    assert_eq!(
        harness.events(),
        vec![
            String::from("evict:scim-user-a"),
            String::from(r#"publish:{"cache_key":"scim-user-a"}"#),
        ]
    );
    harness.close().await;
}

#[tokio::test]
async fn keys_outside_a_team_end_blocked_while_an_admin_blocked_key_keeps_its_metadata() {
    let harness = Harness::open().await;
    harness.seed_user("scim-user-a", None, &[]).await;
    harness.seed_key("key-open", None, "scim-user-a").await;
    harness
        .seed_admin_blocked_key("key-admin", "scim-user-a")
        .await;

    delete(&harness, "scim-user-a").await.unwrap();

    let (blocked_open, metadata_open) = harness.key("key-open").await;
    assert_eq!(blocked_open, Some(true));
    assert_eq!(
        metadata_open.get("scim_blocked"),
        Some(&JsonValue::Bool(true))
    );
    let (blocked_admin, metadata_admin) = harness.key("key-admin").await;
    assert_eq!(blocked_admin, Some(true));
    assert_eq!(
        metadata_admin.get("reason"),
        Some(&JsonValue::String(String::from("admin")))
    );
    assert!(metadata_admin.get("scim_blocked").is_none());
    assert_eq!(
        harness.events(),
        vec![
            String::from("evict:scim-user-a"),
            String::from(r#"publish:{"cache_key":"scim-user-a"}"#),
        ]
    );
    harness.close().await;
}

#[tokio::test]
async fn an_absent_user_row_counts_as_deleted() {
    let harness = Harness::open().await;

    delete_user_row(&harness.store, "scim-user-absent")
        .await
        .unwrap();
    harness.close().await;
}

#[tokio::test]
async fn a_legacy_member_who_is_the_only_member_leaves_the_array_empty() {
    let harness = Harness::open().await;
    harness.seed_user("scim-user-a", None, &["team-solo"]).await;
    harness.seed_team("team-solo", &["scim-user-a"], "[]").await;
    harness.seed_key("key-open", None, "scim-user-a").await;

    delete(&harness, "scim-user-a").await.unwrap();

    assert!(harness.members("team-solo").await.is_empty());
    assert!(harness.updated_at_moved("team-solo").await);
    assert_eq!(
        harness.events(),
        vec![
            String::from("evict:scim-user-a"),
            String::from(r#"publish:{"cache_key":"scim-user-a"}"#),
        ]
    );
    harness.close().await;
}

#[tokio::test]
async fn the_debug_log_names_the_user() {
    let harness = Harness::open().await;
    harness.seed_user("scim-user-a", None, &[]).await;
    let (captured, guard) = capture(Level::DEBUG);

    delete(&harness, "scim-user-a").await.unwrap();

    drop(guard);
    let output = captured.contents();
    assert!(
        output.contains("SCIM DELETE USER request for user_id=scim-user-a"),
        "{output}"
    );
    harness.close().await;
}
