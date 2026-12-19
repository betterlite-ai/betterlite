#![cfg(test)]
mod access;
use crate::mcp::credential_write::CredentialWrites;
use crate::mcp::credential_write::access::ServerAccess;
use crate::mcp::credential_write::tests::{Checks, METHOD, headers, jwt, subjects};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::ui_session::{SessionReadError, UiSessionError};
use rstest::rstest;
use std::future::{Future, ready};
#[derive(Clone, Copy, PartialEq, Eq)]
enum Denial {
    None,
    Route,
    Server,
}
#[rstest]
#[case::allowed(r#"{"user_id":"user"}"#, Denial::None, Some("user"))]
#[case::empty(r#"{"user_id":""}"#, Denial::None, None)]
#[case::missing("{}", Denial::None, None)]
#[case::route_denied(r#"{"user_id":"user"}"#, Denial::Route, None)]
#[case::server_denied(r#"{"user_id":"user"}"#, Denial::Server, None)]
#[tokio::test]
async fn write_permissions(
    #[case] fields: &str,
    #[case] denial: Denial,
    #[case] expected: Option<&str>,
) {
    let writes = CredentialWrites {
        subjects: subjects(fields),
        jwt: jwt(),
        checks: Checks(denial != Denial::Route),
        servers: Checks(denial != Denial::Server),
    };
    let result = writes
        .authorize_oauth_credential_request(&headers("key"), &METHOD, "server")
        .await;
    assert_eq!(result.as_deref(), expected);
}
#[tokio::test]
async fn extracts_without_write_permission() {
    let writes = CredentialWrites {
        subjects: subjects(r#"{"user_id":"user"}"#),
        jwt: jwt(),
        checks: Checks(false),
        servers: Checks(false),
    };
    assert_eq!(
        writes
            .extract_user_id(&headers("key"), &METHOD)
            .await
            .as_deref(),
        Some("user")
    );
    assert_eq!(
        writes
            .extract_user_id(&headers("a.b.c"), &METHOD)
            .await
            .as_deref(),
        Some("user")
    );
}
struct FailedServers;
impl ServerAccess for FailedServers {
    fn can_access(
        &self,
        _auth: &UserAPIKeyAuth,
        _server: &str,
    ) -> impl Future<Output = Result<bool, UiSessionError>> {
        ready(Err(UiSessionError::Read(SessionReadError::Failed(
            "read failure".to_owned(),
        ))))
    }
}
struct UncalledServers;
impl ServerAccess for UncalledServers {
    async fn can_access(
        &self,
        _auth: &UserAPIKeyAuth,
        _server: &str,
    ) -> Result<bool, UiSessionError> {
        panic!("a route rejection must stop before server access");
    }
}
#[tokio::test]
async fn errors_fail_closed_in_order() {
    let writes = CredentialWrites {
        subjects: subjects(r#"{"user_id":"user"}"#),
        jwt: jwt(),
        checks: Checks(true),
        servers: FailedServers,
    };
    assert!(
        writes
            .authorize_oauth_credential_request(&headers("key"), &METHOD, "server")
            .await
            .is_none()
    );
    let denied = CredentialWrites {
        subjects: subjects(r#"{"user_id":"user"}"#),
        jwt: jwt(),
        checks: Checks(false),
        servers: UncalledServers,
    };
    assert!(
        denied
            .authorize_oauth_credential_request(&headers("key"), &METHOD, "server")
            .await
            .is_none()
    );
}
#[tokio::test]
async fn jwt_write_uses_the_credential_route() {
    let writes = CredentialWrites {
        subjects: subjects("{}"),
        jwt: jwt(),
        checks: Checks(true),
        servers: Checks(true),
    };
    assert_eq!(
        writes
            .authorize_oauth_credential_request(&headers("a.b.c"), &METHOD, "server")
            .await
            .as_deref(),
        Some("user")
    );
    assert_eq!(
        *writes.jwt.calls.lock().unwrap(),
        ["/v1/mcp/server/server/oauth-user-credential"]
    );
}
