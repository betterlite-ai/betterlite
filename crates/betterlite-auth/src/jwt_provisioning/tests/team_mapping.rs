use std::sync::Arc;

use crate::jwt_provisioning::error::ProvisioningError;
use crate::jwt_provisioning::fixtures::rows::{team_row, user_row};
use crate::jwt_provisioning::fixtures::support::{log, recorded};
use crate::jwt_provisioning::fixtures::writes::{RecordingWrites, proxy_error};
use crate::jwt_provisioning::team_mapping::map_user_to_teams;

// Without both objects there is nothing to add.
#[tokio::test]
async fn missing_objects_skip_add() {
    let log = log();
    let writes = RecordingWrites::new(Arc::clone(&log));
    let user = user_row(r#"{"user_id":"user-1"}"#);
    let team = team_row(r#"{"team_id":"team-1"}"#);
    map_user_to_teams(None, Some(&team), &writes).await.unwrap();
    map_user_to_teams(Some(&user), None, &writes).await.unwrap();
    assert!(recorded(&log).is_empty());
}

// A roster member with another id is not the user, so the add still runs.
#[tokio::test]
async fn different_member_still_added() {
    let log = log();
    let writes = RecordingWrites::new(Arc::clone(&log));
    let user = user_row(r#"{"user_id":"user-1"}"#);
    let team = team_row(
        r#"{"team_id":"team-1","members_with_roles":[{"user_id":"user-2","role":"user"}]}"#,
    );
    map_user_to_teams(Some(&user), Some(&team), &writes)
        .await
        .unwrap();
    assert_eq!(recorded(&log), ["add:user-1:team-1:proxy_admin"]);
}

// `member.user_id` is falsy when empty, so an empty-id user is not matched by an empty-id member.
#[tokio::test]
async fn empty_ids_still_added() {
    let log = log();
    let writes = RecordingWrites::new(Arc::clone(&log));
    let user = user_row(r#"{"user_id":""}"#);
    let team =
        team_row(r#"{"team_id":"team-1","members_with_roles":[{"user_id":"","role":"user"}]}"#);
    map_user_to_teams(Some(&user), Some(&team), &writes)
        .await
        .unwrap();
    assert_eq!(recorded(&log), ["add::team-1:proxy_admin"]);
}

// A roster that already lists the user, even behind an empty member id, is left alone.
#[tokio::test]
async fn existing_member_skip_add() {
    let log = log();
    let writes = RecordingWrites::new(Arc::clone(&log));
    let user = user_row(r#"{"user_id":"user-1"}"#);
    let team = team_row(
        r#"{"team_id":"team-1","members_with_roles":[
            {"user_id":"","role":"user"},
            {"user_id":"user-1","role":"admin"}
        ]}"#,
    );
    map_user_to_teams(Some(&user), Some(&team), &writes)
        .await
        .unwrap();
    assert!(recorded(&log).is_empty());
}

// The add runs as the internal proxy admin principal.
#[tokio::test]
async fn member_add_admin_principal() {
    let log = log();
    let writes = RecordingWrites::new(Arc::clone(&log));
    let user = user_row(r#"{"user_id":"user-1"}"#);
    let team = team_row(r#"{"team_id":"team-1"}"#);
    map_user_to_teams(Some(&user), Some(&team), &writes)
        .await
        .unwrap();
    assert_eq!(recorded(&log), ["add:user-1:team-1:proxy_admin"]);
}

// A duplicate raised by the write service is swallowed after a debug log.
#[tokio::test]
async fn duplicate_member_ignored() {
    let log = log();
    let writes = RecordingWrites::new(Arc::clone(&log))
        .failing_add(proxy_error("team_member_already_in_team", 400));
    let user = user_row(r#"{"user_id":"user-1"}"#);
    let team = team_row(r#"{"team_id":"team-1"}"#);
    map_user_to_teams(Some(&user), Some(&team), &writes)
        .await
        .unwrap();
    assert_eq!(recorded(&log), ["add:user-1:team-1:proxy_admin"]);
}

// Every other failure keeps its own status and type.
#[tokio::test]
async fn other_member_error_propagates() {
    let log = log();
    let writes = RecordingWrites::new(Arc::clone(&log))
        .failing_add(proxy_error("internal_server_error", 500));
    let user = user_row(r#"{"user_id":"user-1"}"#);
    let team = team_row(r#"{"team_id":"team-1"}"#);
    let error = map_user_to_teams(Some(&user), Some(&team), &writes)
        .await
        .unwrap_err();
    let ProvisioningError::Proxy(exception) = error else {
        panic!("the write service's own exception is re-raised");
    };
    assert_eq!(exception.error_type, "internal_server_error");
    assert_eq!(exception.code, "500");
}
