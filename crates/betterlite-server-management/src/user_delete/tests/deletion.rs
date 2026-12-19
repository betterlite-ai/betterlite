use betterlite_models::decisions::Json;
use betterlite_server_base::audit_events::identity::CallerIdentity;

use super::support::audit::sink_harness;
use super::support::fakes::{
    FakeJwt, FakeSession, Log, RecordingAudit, RecordingInvalidation, grants, key_event_audit,
};
use super::support::rows::{auth, key, team, user, user_with_teams};
use crate::key_events::audit::KeyEventAudit;
use crate::user_delete::audit::{UserAudit as _, UserAuditSubject};
use crate::user_delete::error::{FailureStatus, UserDeleteError};
use crate::user_delete::request::DeleteUserRequest;
use crate::user_delete::service::UserDelete;

struct Rig {
    log: Log,
    session: FakeSession,
    invalidation: RecordingInvalidation,
    audit: RecordingAudit,
    jwt: FakeJwt,
    key_audit: KeyEventAudit,
}

impl Rig {
    fn new(session: FakeSession) -> Self {
        let log = session.log.clone();
        Self {
            invalidation: RecordingInvalidation { log: log.clone() },
            audit: RecordingAudit {
                log: log.clone(),
                enabled: true,
            },
            key_audit: key_event_audit(&log, true),
            jwt: FakeJwt,
            log,
            session,
        }
    }

    fn service(&self) -> UserDelete<'_> {
        UserDelete {
            session: &self.session,
            invalidation: &self.invalidation,
            jwt: &self.jwt,
            audit: &self.audit,
            key_audit: &self.key_audit,
        }
    }

    fn entries(&self) -> Vec<String> {
        self.log.entries()
    }
}

fn ids(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn lines(entries: &[&str]) -> Vec<String> {
    entries.iter().map(|entry| (*entry).to_owned()).collect()
}

fn rejection(error: &UserDeleteError) -> (FailureStatus, String) {
    match error {
        UserDeleteError::Rejection(rejection) => (rejection.status(), rejection.to_string()),
        other @ (UserDeleteError::Caller(_)
        | UserDeleteError::Database(_)
        | UserDeleteError::UserRecord(_)
        | UserDeleteError::KeyRecord(_)
        | UserDeleteError::TeamRecord(_)
        | UserDeleteError::Encode(_)
        | UserDeleteError::Jwt(_)
        | UserDeleteError::Audit(_)
        | UserDeleteError::KeyAudit(_)
        | UserDeleteError::Invalidation(_)) => panic!("expected a rejection, got {other}"),
    }
}

fn position(entries: &[String], wanted: &str) -> usize {
    entries
        .iter()
        .position(|entry| entry == wanted)
        .unwrap_or_else(|| panic!("{wanted} is missing"))
}

fn in_order(entries: &[String], pairs: &[(&str, &str)]) {
    for (earlier, later) in pairs {
        assert!(
            position(entries, earlier) < position(entries, later),
            "{earlier} is recorded before {later}"
        );
    }
}

#[tokio::test]
async fn delete_user() {
    let session = FakeSession::new(&Log::default())
        .with_users(vec![user_with_teams("u-one", &["t-one"]), user("u-two")])
        .with_teams(vec![team("t-one", &["u-one", "u-two", "u-three"])])
        .with_keys(vec![key("k-u-one", "u-one"), key("k-u-two", "u-two")]);
    let rig = Rig::new(session);
    let count = rig
        .service()
        .delete_users(
            Some(&ids(&["u-one", "u-two"])),
            &auth(Some("admin-user"), "proxy_admin"),
            None,
        )
        .await
        .expect("a proxy admin deletes both users");
    assert_eq!(count, 2);
    assert_eq!(
        rig.entries(),
        lines(&[
            "user:u-one",
            "audit_deleted:u-one:",
            "teams:t-one",
            "roster:t-one:u-two,u-three",
            "user:u-two",
            "audit_deleted:u-two:",
            "teams:",
            "keys:u-one,u-two",
            "delete_keys:u-one,u-two",
            "key_audit:k-u-one",
            "key_audit:k-u-two",
            "key_objects:k-u-one,k-u-two",
            "evict:jwt_key_mapping:issuer-a:sub:k-u-one,jwt_key_mapping:issuer-a:sub:k-u-two",
            "delete_invitations:u-one,u-two",
            "delete_org_memberships:u-one,u-two",
            "delete_team_memberships:u-one,u-two",
            "delete_users:u-one,u-two",
            "evict:u-one,u-two",
        ])
    );
}

#[tokio::test]
async fn delete_forbidden() {
    let session = FakeSession::new(&Log::default()).with_users(vec![user("victim")]);
    let rig = Rig::new(session);
    let error = rig
        .service()
        .delete_users(
            Some(&ids(&["victim"])),
            &auth(Some("plain-user"), "internal_user"),
            None,
        )
        .await
        .expect_err("an internal user without admin organizations is refused");
    let (status, message) = rejection(&error);
    assert_eq!(status, FailureStatus::Forbidden);
    assert_eq!(
        message,
        "Only PROXY_ADMIN or ORG_ADMIN users may delete users."
    );
    assert_eq!(rig.entries(), lines(&["org_admin_org_ids:plain-user"]));

    // a caller key with no user id cannot hold an organization membership at all
    let without_caller = rig
        .service()
        .delete_users(Some(&ids(&["victim"])), &auth(None, "internal_user"), None)
        .await
        .expect_err("a caller key with no user id cannot hold an organization membership");
    assert_eq!(rejection(&without_caller).0, FailureStatus::Forbidden);
}

#[tokio::test]
async fn no_database() {
    let mut session = FakeSession::new(&Log::default());
    session.world.connected = false;
    let rig = Rig::new(session);
    let error = rig
        .service()
        .delete_users(
            Some(&ids(&["u-one"])),
            &auth(Some("admin-user"), "proxy_admin"),
            None,
        )
        .await
        .expect_err("a proxy without a database cannot delete");
    let (status, message) = rejection(&error);
    assert_eq!(status, FailureStatus::Internal);
    assert_eq!(message, "No db connected");
    // the database check runs before the null body check
    let without_body = rig
        .service()
        .delete_users(None, &auth(Some("admin-user"), "proxy_admin"), None)
        .await
        .expect_err("the database check runs before the null body check");
    assert_eq!(rejection(&without_body).0, FailureStatus::Internal);
    assert!(rig.entries().is_empty());
}

#[tokio::test]
async fn null_user_ids() {
    let rig = Rig::new(FakeSession::new(&Log::default()));
    let error = rig
        .service()
        .delete_users(None, &auth(Some("admin-user"), "proxy_admin"), None)
        .await
        .expect_err("a null target list is rejected");
    let (status, message) = rejection(&error);
    assert_eq!(status, FailureStatus::BadRequest);
    assert_eq!(message, "No user id passed in");
    assert!(rig.entries().is_empty());
}

#[tokio::test]
async fn empty_user_ids() {
    let rig = Rig::new(FakeSession::new(&Log::default()));
    let count = rig
        .service()
        .delete_users(
            Some(&ids(&[])),
            &auth(Some("admin-user"), "proxy_admin"),
            None,
        )
        .await
        .expect("an empty target list deletes nothing");
    assert_eq!(count, 0);
    assert_eq!(
        rig.entries(),
        lines(&[
            "keys:",
            "delete_keys:",
            "key_objects:",
            "evict:",
            "delete_invitations:",
            "delete_org_memberships:",
            "delete_team_memberships:",
            "delete_users:",
            "evict:",
        ])
    );
}

#[tokio::test]
async fn missing_target() {
    let rig = Rig::new(FakeSession::new(&Log::default()));
    let error = rig
        .service()
        .delete_users(
            Some(&ids(&["ghost"])),
            &auth(Some("admin-user"), "proxy_admin"),
            None,
        )
        .await
        .expect_err("a missing target is a 404");
    let (status, message) = rejection(&error);
    assert_eq!(status, FailureStatus::NotFound);
    assert_eq!(message, "User not found, passed user_id=ghost");
    assert_eq!(rig.entries(), lines(&["user:ghost"]));
}

#[tokio::test]
async fn org_admin_all_memberships() {
    let session = FakeSession::new(&Log::default())
        .with_users(vec![user("u-a")])
        .with_admin_orgs("org-admin", &["org-a", "org-b"])
        .with_target_orgs(grants(&[("u-a", "org-a"), ("u-a", "org-b")]));
    let rig = Rig::new(session);
    let count = rig
        .service()
        .delete_users(
            Some(&ids(&["u-a"])),
            &auth(Some("org-admin"), "internal_user"),
            None,
        )
        .await
        .expect("an org admin deletes a target inside their whole scope");
    assert_eq!(count, 1);
    assert_eq!(
        rig.entries(),
        lines(&[
            "org_admin_org_ids:org-admin",
            "target_orgs:u-a",
            "user:u-a",
            "audit_deleted:u-a:",
            "teams:",
            "keys:u-a",
            "delete_keys:u-a",
            "key_objects:",
            "evict:",
            "delete_invitations:u-a",
            "delete_org_memberships:u-a",
            "delete_team_memberships:u-a",
            "delete_users:u-a",
            "evict:u-a",
        ])
    );
}

#[tokio::test]
async fn target_without_org() {
    let session = FakeSession::new(&Log::default())
        .with_users(vec![user("u-none")])
        .with_admin_orgs("org-admin", &["org-a"]);
    let rig = Rig::new(session);
    let error = rig
        .service()
        .delete_users(
            Some(&ids(&["u-none"])),
            &auth(Some("org-admin"), "internal_user"),
            None,
        )
        .await
        .expect_err("a target in no organization needs a proxy admin");
    let (status, message) = rejection(&error);
    assert_eq!(status, FailureStatus::Forbidden);
    assert_eq!(
        message,
        "User u-none is not within your admin scope. Only PROXY_ADMIN may delete users outside your administered organizations."
    );
    assert_eq!(
        rig.entries(),
        lines(&[
            "org_admin_org_ids:org-admin",
            "target_orgs:u-none",
            "user:u-none"
        ])
    );
}

#[tokio::test]
async fn target_outside_org() {
    let session = FakeSession::new(&Log::default())
        .with_users(vec![user("u-mixed")])
        .with_admin_orgs("org-admin", &["org-a"])
        .with_target_orgs(grants(&[("u-mixed", "org-a"), ("u-mixed", "org-b")]));
    let rig = Rig::new(session);
    let error = rig
        .service()
        .delete_users(
            Some(&ids(&["u-mixed"])),
            &auth(Some("org-admin"), "internal_user"),
            None,
        )
        .await
        .expect_err("a target with any organization outside the scope needs a proxy admin");
    let (status, message) = rejection(&error);
    assert_eq!(status, FailureStatus::Forbidden);
    assert!(message.contains("User u-mixed is not within your admin scope."));
}

#[tokio::test]
async fn supplied_org_no_bypass() {
    // pydantic ignores organization_id and organizations, so the handler cannot read them
    let value: Json = serde_json::from_str(
        r#"{"user_ids": ["u-b"], "organization_id": "org-a", "organizations": ["org-a"]}"#,
    )
    .expect("the probe body is JSON");
    let request = DeleteUserRequest::from_value(&value).expect("the extra fields are ignored");
    assert_eq!(request.user_ids, ids(&["u-b"]));

    let session = FakeSession::new(&Log::default())
        .with_users(vec![user("u-b")])
        .with_admin_orgs("org-admin", &["org-a"])
        .with_target_orgs(grants(&[("u-b", "org-b")]));
    let rig = Rig::new(session);
    let error = rig
        .service()
        .delete_users(
            Some(&request.user_ids),
            &auth(Some("org-admin"), "internal_user"),
            None,
        )
        .await
        .expect_err("supplying the caller's own organization id cannot widen the scope");
    let (status, _message) = rejection(&error);
    assert_eq!(status, FailureStatus::Forbidden);
}

#[tokio::test]
async fn empty_caller_scope() {
    let session = FakeSession::new(&Log::default())
        .with_users(vec![user("u-a")])
        .with_admin_orgs("org-admin", &["", ""]);
    let rig = Rig::new(session);
    let error = rig
        .service()
        .delete_users(
            Some(&ids(&["u-a"])),
            &auth(Some("org-admin"), "internal_user"),
            None,
        )
        .await
        .expect_err("empty organization ids are not an admin scope");
    let (status, message) = rejection(&error);
    assert_eq!(status, FailureStatus::Forbidden);
    assert_eq!(
        message,
        "Only PROXY_ADMIN or ORG_ADMIN users may delete users."
    );
    assert_eq!(rig.entries(), lines(&["org_admin_org_ids:org-admin"]));
}

#[tokio::test]
async fn unchanged_roster() {
    let session = FakeSession::new(&Log::default())
        .with_users(vec![user_with_teams("u-one", &["t-one"])])
        .with_teams(vec![team("t-one", &["u-two"])]);
    let rig = Rig::new(session);
    let count = rig
        .service()
        .delete_users(
            Some(&ids(&["u-one"])),
            &auth(Some("admin-user"), "proxy_admin"),
            None,
        )
        .await
        .expect("the target is deleted without a roster write");
    assert_eq!(count, 1);
    let entries = rig.entries();
    assert!(entries.contains(&String::from("teams:t-one")));
    assert!(
        !entries.iter().any(|entry| entry.starts_with("roster:")),
        "a team that does not list the user is left unchanged"
    );
}

#[tokio::test]
async fn earliest_roster_write_survives_later_failure() {
    let session = FakeSession::new(&Log::default())
        .with_users(vec![user_with_teams("u-one", &["t-one"])])
        .with_teams(vec![team("t-one", &["u-one"])]);
    let rig = Rig::new(session);
    let error = rig
        .service()
        .delete_users(
            Some(&ids(&["u-one", "ghost"])),
            &auth(Some("admin-user"), "proxy_admin"),
            None,
        )
        .await
        .expect_err("the second target is missing");
    assert_eq!(rejection(&error).0, FailureStatus::NotFound);
    assert_eq!(
        rig.entries(),
        lines(&[
            "user:u-one",
            "audit_deleted:u-one:",
            "teams:t-one",
            "roster:t-one:",
            "user:ghost",
        ])
    );
}

#[tokio::test]
async fn deletion_effect_order() {
    let session = FakeSession::new(&Log::default())
        .with_users(vec![user_with_teams("u-one", &["t-one"])])
        .with_teams(vec![team("t-one", &["u-one"])])
        .with_keys(vec![key("k-one", "u-one")]);
    let rig = Rig::new(session);
    rig.service()
        .delete_users(
            Some(&ids(&["u-one"])),
            &auth(Some("admin-user"), "proxy_admin"),
            Some("header-actor"),
        )
        .await
        .expect("the target is deleted");
    let entries = rig.entries();
    in_order(
        &entries,
        &[
            ("audit_deleted:u-one:header-actor", "roster:t-one:"),
            ("roster:t-one:", "keys:u-one"),
            ("keys:u-one", "delete_keys:u-one"),
            ("delete_keys:u-one", "key_audit:k-one"),
            ("key_audit:k-one", "key_objects:k-one"),
            (
                "key_objects:k-one",
                "evict:jwt_key_mapping:issuer-a:sub:k-one",
            ),
            (
                "evict:jwt_key_mapping:issuer-a:sub:k-one",
                "delete_invitations:u-one",
            ),
            ("delete_invitations:u-one", "delete_org_memberships:u-one"),
            (
                "delete_org_memberships:u-one",
                "delete_team_memberships:u-one",
            ),
            ("delete_team_memberships:u-one", "delete_users:u-one"),
            ("delete_users:u-one", "evict:u-one"),
        ],
    );
}

#[tokio::test]
async fn partial_failure_keeps_the_prefix() {
    let session = FakeSession::new(&Log::default()).with_users(vec![user("u-one")]);
    let rig = Rig::new(session);
    rig.log.fail_at("delete_team_memberships");
    let error = rig
        .service()
        .delete_users(
            Some(&ids(&["u-one"])),
            &auth(Some("admin-user"), "proxy_admin"),
            None,
        )
        .await
        .expect_err("the team membership delete is the injected failure");
    assert!(matches!(error, UserDeleteError::Encode(_)));
    let entries = rig.entries();
    assert!(entries.contains(&String::from("delete_invitations:u-one")));
    assert!(entries.contains(&String::from("delete_org_memberships:u-one")));
    assert!(!entries.contains(&String::from("delete_users:u-one")));
    assert!(!entries.iter().any(|entry| entry == "evict:u-one"));
}

#[tokio::test]
async fn empty_keys_skip_audit() {
    let session = FakeSession::new(&Log::default()).with_users(vec![user("u-one")]);
    let rig = Rig::new(session);
    rig.service()
        .delete_users(
            Some(&ids(&["u-one"])),
            &auth(Some("admin-user"), "proxy_admin"),
            None,
        )
        .await
        .expect("the target is deleted");
    let entries = rig.entries();
    assert!(entries.contains(&String::from("keys:u-one")));
    assert!(entries.contains(&String::from("delete_keys:u-one")));
    assert!(
        !entries.iter().any(|entry| entry.starts_with("key_audit:")),
        "no key audit is scheduled for an empty selection"
    );
}

#[tokio::test]
async fn audit_disabled() {
    let session = FakeSession::new(&Log::default()).with_users(vec![user("u-one")]);
    let mut rig = Rig::new(session);
    rig.audit.enabled = false;
    rig.service()
        .delete_users(
            Some(&ids(&["u-one"])),
            &auth(Some("admin-user"), "proxy_admin"),
            None,
        )
        .await
        .expect("the target is deleted without an audit");
    assert!(
        !rig.entries()
            .iter()
            .any(|entry| entry.starts_with("audit_"))
    );

    let harness = sink_harness(false);
    harness
        .audit
        .schedule_deleted(&UserAuditSubject {
            user: &user("u-one"),
            caller: &CallerIdentity::default(),
            changed_by: Some("header-actor"),
        })
        .expect("a disabled sink refuses without an error");
    harness.drain().await;
    assert!(harness.records().is_empty());
}

#[tokio::test]
async fn changed_by_authorized() {
    let allowed = CallerIdentity {
        user_id: Some(String::from("caller-id")),
        api_key: None,
        metadata: Some(
            serde_json::from_str(r#"{"allow_litellm_changed_by_header": true}"#)
                .expect("the probe metadata is JSON"),
        ),
        team_metadata: None,
    };
    let harness = sink_harness(true);
    harness
        .audit
        .schedule_deleted(&UserAuditSubject {
            user: &user("u-one"),
            caller: &allowed,
            changed_by: Some("header-actor"),
        })
        .expect("the audit record builds");
    harness.drain().await;
    assert_eq!(
        harness.records()[0].changed_by.as_deref(),
        Some("header-actor")
    );
}

#[tokio::test]
async fn changed_by_denied() {
    let denied = CallerIdentity {
        user_id: Some(String::from("caller-id")),
        api_key: None,
        metadata: None,
        team_metadata: None,
    };
    let harness = sink_harness(true);
    harness
        .audit
        .schedule_deleted(&UserAuditSubject {
            user: &user("u-two"),
            caller: &denied,
            changed_by: Some("header-actor"),
        })
        .expect("the audit record builds");
    harness.drain().await;
    assert_eq!(
        harness.records()[0].changed_by.as_deref(),
        Some("caller-id")
    );
}

#[tokio::test]
async fn changed_by_anonymous() {
    let anonymous = CallerIdentity::default();
    let harness = sink_harness(true);
    harness
        .audit
        .schedule_deleted(&UserAuditSubject {
            user: &user("u-three"),
            caller: &anonymous,
            changed_by: None,
        })
        .expect("the audit record builds");
    harness.drain().await;
    assert_eq!(
        harness.records()[0].changed_by.as_deref(),
        Some("LiteLLM Proxy Admin")
    );
}
