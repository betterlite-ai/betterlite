use std::panic::Location;

use betterlite_server_base::team_access::error::TeamAccessError;

use crate::scim_user_delete::error::{ScimUserDeleteCaught, ScimUserDeleteError};
use crate::team_member_delete::error::{MemberDeleteError, MemberDeleteRejection};

fn member_delete(source: MemberDeleteError) -> ScimUserDeleteError {
    ScimUserDeleteError::MemberDelete {
        team_id: String::from("team-a"),
        source: Box::new(source),
        location: Location::caller(),
    }
}

#[test]
fn a_forbidden_roster_removal_keeps_litellms_403_and_message() {
    let rejection = MemberDeleteRejection::Forbidden {
        route: "team/member_delete",
        team_id: String::from("team-a"),
    };
    let expected = rejection.to_string();
    let error = member_delete(MemberDeleteError::Rejection(rejection));

    let caught = error.caught();
    let ScimUserDeleteCaught::Http {
        status_code,
        detail,
    } = caught
    else {
        panic!("expected the roster removal 403, got {caught:?}");
    };
    assert_eq!(status_code, 403);
    assert_eq!(detail, expected);
}

#[test]
fn an_unknown_roster_team_is_the_400_bad_request() {
    let error = member_delete(MemberDeleteError::Rejection(
        MemberDeleteRejection::UnknownTeam(String::from("team-a")),
    ));

    let caught = error.caught();
    let ScimUserDeleteCaught::Http {
        status_code,
        detail,
    } = caught
    else {
        panic!("expected the unknown team 400, got {caught:?}");
    };
    assert_eq!(status_code, 400);
    assert_eq!(detail, "Team id=team-a does not exist in db");
}

#[test]
fn a_roster_removal_without_a_database_is_the_500() {
    let error = member_delete(MemberDeleteError::Rejection(
        MemberDeleteRejection::NoDatabase,
    ));

    let caught = error.caught();
    let ScimUserDeleteCaught::Http {
        status_code,
        detail,
    } = caught
    else {
        panic!("expected the no-database 500, got {caught:?}");
    };
    assert_eq!(status_code, 500);
    assert_eq!(detail, "No db connected");
}

#[test]
fn a_team_permission_refusal_passes_its_proxy_exception_through() {
    let access = TeamAccessError::NotTeamMember {
        team_id: String::from("team-a"),
        route: String::from("team/member_delete"),
    };
    let expected = access.to_string();
    let error = member_delete(MemberDeleteError::Access(access));

    let caught = error.caught();
    let ScimUserDeleteCaught::Proxy(exception) = caught else {
        panic!("expected the permission ProxyException, got {caught:?}");
    };
    assert_eq!(exception.error_type, "team_member_permission_error");
    assert_eq!(exception.param.as_deref(), Some("team/member_delete"));
    assert_eq!(exception.message, expected);
}

#[test]
fn a_team_access_denial_is_the_403_http_refusal() {
    let error = member_delete(MemberDeleteError::Access(TeamAccessError::Denied));

    let caught = error.caught();
    let ScimUserDeleteCaught::Http {
        status_code,
        detail,
    } = caught
    else {
        panic!("expected the access denial 403, got {caught:?}");
    };
    assert_eq!(status_code, 403);
    assert_eq!(detail, "You do not have access to this team");
}

#[test]
fn a_team_access_lookup_error_is_a_plain_500() {
    let access = TeamAccessError::UnknownPermission {
        value: String::from("not-a-route"),
    };
    let error = member_delete(MemberDeleteError::Access(access));

    let caught = error.caught();
    let ScimUserDeleteCaught::Failure {
        status_code,
        database_error,
        ..
    } = caught
    else {
        panic!("expected the access lookup 500, got {caught:?}");
    };
    assert!(status_code.is_none());
    assert!(database_error.is_none());
}

#[test]
fn a_missing_roster_row_is_a_plain_500() {
    let error = member_delete(MemberDeleteError::MissingRow);

    let caught = error.caught();
    let ScimUserDeleteCaught::Failure { database_error, .. } = caught else {
        panic!("expected the missing row 500, got {caught:?}");
    };
    assert!(database_error.is_none());
}
