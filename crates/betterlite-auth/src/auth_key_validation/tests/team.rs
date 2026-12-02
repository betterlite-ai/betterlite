use betterlite_db::budget_permission_rows::LiteLLMObjectPermissionTable;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_validation::ports::{ProjectSnapshot, TeamSnapshot};
use crate::auth_key_validation::validate_resolved_virtual_key;
use crate::resolved_key::auth::UserAPIKeyAuth;

use super::support::{DepsOptions, Harness, TeamScript, key, payload, validation_request};

fn permission(id: &str) -> LiteLLMObjectPermissionTable {
    serde_json::from_str(&format!(r#"{{"object_permission_id":"{id}"}}"#))
        .expect("the fixture permission parses")
}

fn permission_id(token: &UserAPIKeyAuth) -> Option<&str> {
    token
        .extra
        .team_object_permission
        .as_ref()
        .map(|permission| permission.object_permission_id.as_str())
}

#[tokio::test]
async fn ui_team_and_http_lookup_failure_use_token_fields() {
    let harness = Harness::new();
    harness
        .teams
        .as_ref()
        .unwrap()
        .script(TeamScript::Found(TeamSnapshot {
            metadata: Some(payload(r#"{"fetched":true}"#)),
            object_permission: Some(permission("perm-fetched")),
        }));
    *harness.permissions.as_ref().unwrap().answer.lock().unwrap() =
        Some(permission("perm-resolved"));
    let token = key(&format!(
        r#"{{"token":"sk-team","team_id":"{UI_TEAM_ID}","team_metadata":{{"kept":1}},"team_object_permission_id":"perm-token"}}"#
    ));
    let outcome = validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    )
    .await
    .unwrap();
    assert!(
        harness
            .teams
            .as_ref()
            .unwrap()
            .calls
            .lock()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        harness
            .permissions
            .as_ref()
            .unwrap()
            .calls
            .lock()
            .unwrap()
            .clone(),
        vec![Some("perm-token".to_owned())]
    );
    assert_eq!(permission_id(&outcome.token), Some("perm-resolved"));
    assert_eq!(
        outcome.token.view.team_metadata,
        Some(payload(r#"{"kept":1}"#))
    );

    let harness = Harness::new();
    harness
        .teams
        .as_ref()
        .unwrap()
        .script(TeamScript::HttpFailure);
    *harness.permissions.as_ref().unwrap().answer.lock().unwrap() = Some(permission("perm-http"));
    let token = key(
        r#"{"token":"sk-team","team_id":"team-1","team_metadata":{"kept":1},"team_object_permission_id":"perm-token"}"#,
    );
    let outcome = validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    )
    .await
    .unwrap();
    assert_eq!(
        harness
            .teams
            .as_ref()
            .unwrap()
            .calls
            .lock()
            .unwrap()
            .clone(),
        vec!["team-1"]
    );
    assert_eq!(permission_id(&outcome.token), Some("perm-http"));
    assert_eq!(
        outcome.token.view.team_metadata,
        Some(payload(r#"{"kept":1}"#))
    );
}

#[tokio::test]
async fn team_nonhttp_failure_propagates() {
    let harness = Harness::new();
    harness
        .teams
        .as_ref()
        .unwrap()
        .script(TeamScript::Failure("the team read failed".to_owned()));
    let token = key(r#"{"token":"sk-team","team_id":"team-1"}"#);
    let error = validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    )
    .await
    .unwrap_err();
    let AuthFailure::Other { message, .. } = error else {
        panic!("a non-HTTP team failure is a plain exception");
    };
    assert_eq!(message, "the team read failed");
    assert!(
        harness
            .permissions
            .as_ref()
            .unwrap()
            .calls
            .lock()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn team_metadata_and_permission_refresh() {
    let harness = Harness::new();
    harness
        .teams
        .as_ref()
        .unwrap()
        .script(TeamScript::Found(TeamSnapshot {
            metadata: Some(payload(r#"{"fetched":true}"#)),
            object_permission: Some(permission("perm-fetched")),
        }));
    let token = key(
        r#"{"token":"sk-team","team_id":"team-1","team_metadata":{"stale":1},"team_object_permission_id":"perm-old"}"#,
    );
    let outcome = validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    )
    .await
    .unwrap();
    assert_eq!(
        outcome.token.view.team_metadata,
        Some(payload(r#"{"fetched":true}"#))
    );
    assert_eq!(permission_id(&outcome.token), Some("perm-fetched"));
    assert!(
        harness
            .permissions
            .as_ref()
            .unwrap()
            .calls
            .lock()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn missing_team_clears_only_permission() {
    let harness = Harness::new();
    let token = key(
        r#"{"token":"sk-team","team_metadata":{"kept":1},"team_object_permission":{"object_permission_id":"old"}}"#,
    );
    let outcome = validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    )
    .await
    .unwrap();
    assert!(outcome.token.extra.team_object_permission.is_none());
    assert_eq!(
        outcome.token.view.team_metadata,
        Some(payload(r#"{"kept":1}"#))
    );
    assert!(
        harness
            .teams
            .as_ref()
            .unwrap()
            .calls
            .lock()
            .unwrap()
            .is_empty()
    );
    assert!(
        harness
            .permissions
            .as_ref()
            .unwrap()
            .calls
            .lock()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn project_metadata_alias_refresh() {
    let harness = Harness::new();
    *harness.projects.as_ref().unwrap().answer.lock().unwrap() = Some(ProjectSnapshot {
        metadata: Some(payload(r#"{"fresh":true}"#)),
        alias: Some("fresh-project".to_owned()),
    });
    let token = key(
        r#"{"token":"sk-project","project_id":"proj-1","project_metadata":{"stale":1},"project_alias":"old"}"#,
    );
    let outcome = validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    )
    .await
    .unwrap();
    assert_eq!(
        outcome.token.view.project_metadata,
        Some(payload(r#"{"fresh":true}"#))
    );
    assert_eq!(
        outcome.token.view.project_alias.as_deref(),
        Some("fresh-project")
    );
    assert_eq!(
        harness
            .projects
            .as_ref()
            .unwrap()
            .calls
            .lock()
            .unwrap()
            .clone(),
        vec!["proj-1"]
    );

    let harness = Harness::new();
    let token = key(
        r#"{"token":"sk-project","project_id":"proj-1","project_metadata":{"stale":1},"project_alias":"old"}"#,
    );
    let outcome = validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    )
    .await
    .unwrap();
    assert_eq!(
        outcome.token.view.project_metadata,
        Some(payload(r#"{"stale":1}"#))
    );
    assert_eq!(outcome.token.view.project_alias.as_deref(), Some("old"));

    let harness = Harness::new();
    let token = key(r#"{"token":"sk-project"}"#);
    validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    )
    .await
    .unwrap();
    assert!(
        harness
            .projects
            .as_ref()
            .unwrap()
            .calls
            .lock()
            .unwrap()
            .is_empty()
    );
}
