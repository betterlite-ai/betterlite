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

    match error.caught() {
        ScimUserDeleteCaught::Http {
            status_code,
            detail,
        } => {
            assert_eq!(status_code, 403);
            assert_eq!(detail, expected);
        }
        other => panic!("expected the roster removal 403, got {other:?}"),
    }
}

#[test]
fn an_unknown_roster_team_is_the_400_bad_request() {
    let error = member_delete(MemberDeleteError::Rejection(
        MemberDeleteRejection::UnknownTeam(String::from("team-a")),
    ));

    match error.caught() {
        ScimUserDeleteCaught::Http {
            status_code,
            detail,
        } => {
            assert_eq!(status_code, 400);
            assert_eq!(detail, "Team id=team-a does not exist in db");
        }
        other => panic!("expected the unknown team 400, got {other:?}"),
    }
}

#[test]
fn a_roster_removal_without_a_database_is_the_500() {
    let error = member_delete(MemberDeleteError::Rejection(
        MemberDeleteRejection::NoDatabase,
    ));

    match error.caught() {
        ScimUserDeleteCaught::Http {
            status_code,
            detail,
        } => {
            assert_eq!(status_code, 500);
            assert_eq!(detail, "No db connected");
        }
        other => panic!("expected the no-database 500, got {other:?}"),
    }
}

#[test]
fn a_team_permission_refusal_passes_its_proxy_exception_through() {
    let access = TeamAccessError::NotTeamMember {
        team_id: String::from("team-a"),
        route: String::from("team/member_delete"),
    };
    let expected = access.to_string();
    let error = member_delete(MemberDeleteError::Access(access));

    match error.caught() {
        ScimUserDeleteCaught::Proxy(exception) => {
            assert_eq!(exception.error_type, "team_member_permission_error");
            assert_eq!(exception.param.as_deref(), Some("team/member_delete"));
            assert_eq!(exception.message, expected);
        }
        other => panic!("expected the permission ProxyException, got {other:?}"),
    }
}

#[test]
fn a_team_access_denial_is_the_403_http_refusal() {
    let error = member_delete(MemberDeleteError::Access(TeamAccessError::Denied));

    match error.caught() {
        ScimUserDeleteCaught::Http {
            status_code,
            detail,
        } => {
            assert_eq!(status_code, 403);
            assert_eq!(detail, "You do not have access to this team");
        }
        other => panic!("expected the access denial 403, got {other:?}"),
    }
}

#[test]
fn a_team_access_lookup_error_is_a_plain_500() {
    let access = TeamAccessError::UnknownPermission {
        value: String::from("not-a-route"),
    };
    let error = member_delete(MemberDeleteError::Access(access));

    match error.caught() {
        ScimUserDeleteCaught::Failure {
            status_code,
            database_error,
            ..
        } => {
            assert!(status_code.is_none());
            assert!(database_error.is_none());
        }
        other => panic!("expected the access lookup 500, got {other:?}"),
    }
}

#[test]
fn a_missing_roster_row_is_a_plain_500() {
    let error = member_delete(MemberDeleteError::MissingRow);

    match error.caught() {
        ScimUserDeleteCaught::Failure { database_error, .. } => assert!(database_error.is_none()),
        other => panic!("expected the missing row 500, got {other:?}"),
    }
}
