use std::collections::BTreeMap;
use std::convert::Infallible;

use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_server_base::team_access::error::TeamAccessError;
use rstest::rstest;

use crate::team_info::access::MembershipError;
use crate::team_info::error::TeamInfoError;
use crate::team_info::source::{DATABASE_NOT_CONNECTED, TeamInfoRowError};

use super::support;

// The exception fields own_exception_mapping compares for a case.
struct Expected {
    status: u16,
    message: Option<&'static str>,
    error_type: &'static str,
    param: Option<&'static str>,
}

#[rstest]
#[case::no_database(
    "no database",
    TeamInfoError::DatabaseNotConnected,
    Expected {
        status: 500,
        message: Some(DATABASE_NOT_CONNECTED),
        error_type: "auth_error",
        param: Some("None"),
    }
)]
#[case::no_team_id(
    "no team id",
    TeamInfoError::MissingTeamId,
    Expected {
        status: 422,
        message: Some("Malformed request. No team id passed in."),
        error_type: "auth_error",
        param: Some("None"),
    }
)]
#[case::not_found(
    "not found",
    TeamInfoError::NotFound {
        team_id: String::from("t1"),
    },
    Expected {
        status: 404,
        message: Some("Team not found, passed team id: t1."),
        error_type: "auth_error",
        param: Some("None"),
    }
)]
#[case::other_team_key(
    "other team key",
    TeamInfoError::Membership(MembershipError::OtherTeamKey {
        key_team: String::from("t2"),
        team: String::from("t1"),
    }),
    Expected {
        status: 403,
        message: Some("Team key for team=t2 not authorized to access this team=t1"),
        error_type: "auth_error",
        param: Some("None"),
    }
)]
#[case::anonymous_key(
    "anonymous key",
    TeamInfoError::Membership(MembershipError::AnonymousKey {
        team: String::from("t1"),
    }),
    Expected {
        status: 403,
        message: Some(
            "API key not authorized to access this team=t1. No user_id or team_id associated with this key.",
        ),
        error_type: "auth_error",
        param: Some("None"),
    }
)]
#[case::outsider(
    "outsider",
    TeamInfoError::Membership(MembershipError::User {
        user_id: String::from("u9"),
        team: String::from("t1"),
    }),
    Expected {
        status: 403,
        message: Some("User=u9 not authorized to access this team=t1"),
        error_type: "auth_error",
        param: Some("None"),
    }
)]
#[case::denied_http_exception(
    "denied http exception",
    TeamInfoError::Membership(MembershipError::Access(TeamAccessError::Denied)),
    Expected {
        status: 403,
        message: Some("You do not have access to this team"),
        error_type: "auth_error",
        param: Some("None"),
    }
)]
#[case::denied_direct(
    "denied direct",
    TeamInfoError::Access(TeamAccessError::Denied),
    Expected {
        status: 400,
        message: Some("Authentication Error, You do not have access to this team"),
        error_type: "auth_error",
        param: Some("None"),
    }
)]
#[case::team_member_permission(
    "team member permission",
    TeamInfoError::Membership(MembershipError::Access(TeamAccessError::NotTeamMember {
        team_id: String::from("t1"),
        route: String::from("key/info"),
    })),
    Expected {
        status: 401,
        message: None,
        error_type: "team_member_permission_error",
        param: Some("key/info"),
    }
)]
#[case::undecodable_row(
    "undecodable row",
    TeamInfoError::Row(TeamInfoRowError::NotAnObject),
    Expected {
        status: 400,
        message: Some("Authentication Error, the stored team row is not a JSON object"),
        error_type: "auth_error",
        param: Some("None"),
    }
)]
#[case::store_failure(
    "store failure",
    TeamInfoError::Store(support::decode_failure()),
    Expected {
        status: 400,
        message: Some("Authentication Error, a stored row cannot be decoded"),
        error_type: "auth_error",
        param: Some("None"),
    }
)]
#[tokio::test]
async fn own_exception_mapping(
    #[case] name: &str,
    #[case] error: TeamInfoError<Infallible>,
    #[case] expected: Expected,
) {
    assert_eq!(error.failure().status, expected.status, "{name}");
    let proxy_message = error.failure().message;
    let facts = error.facts();
    assert_eq!(facts.class_name, "ProxyException", "{name}");
    assert_eq!(
        facts.message.as_deref(),
        Some(proxy_message.as_str()),
        "{name}"
    );
    assert_eq!(facts.status_code, Some(expected.status), "{name}");
    assert_eq!(facts.response_status_code, Some(expected.status), "{name}");
    let traceback = error.traceback();
    assert!(
        traceback.starts_with(&error.to_string()),
        "the traceback starts with the mapped error: {name}"
    );
    if name == "store failure" {
        assert!(
            traceback.lines().count() > 1,
            "a source keeps its own traceback line: {name}"
        );
    }
    let exception = error.into_proxy_exception();
    if let Some(expected_message) = expected.message {
        assert_eq!(exception.message, expected_message, "{name}");
    }
    assert_eq!(exception.error_type, expected.error_type, "{name}");
    assert_eq!(exception.param.as_deref(), expected.param, "{name}");
    assert_eq!(exception.code, expected.status.to_string(), "{name}");
}

#[tokio::test]
async fn downstream_proxy_exception() {
    let downstream = ProxyException::new(ProxyExceptionInit {
        message: String::from("Not allowed to call this route"),
        error_type: ProxyErrorTypes::TeamMemberPermissionError.to_string(),
        param: Some(String::from("key/info")),
        code: ExceptionCode::Status(401),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    let error: TeamInfoError<Infallible> = TeamInfoError::Proxy(Box::new(downstream.clone()));
    assert_eq!(error.failure().status, 401);
    assert_eq!(error.failure().message, "Not allowed to call this route");
    let facts = error.facts();
    assert_eq!(facts.class_name, "ProxyException");
    assert_eq!(facts.status_code, Some(401));
    assert_eq!(error.into_proxy_exception(), downstream);
}
