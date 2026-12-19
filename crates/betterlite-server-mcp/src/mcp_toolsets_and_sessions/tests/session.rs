#![cfg(test)]

use axum::http::StatusCode;
use rstest::rstest;

use super::support::{
    SessionFixture, TestIssue, admin, call, delete, get, no_role, session_report,
    terminate_response, user, viewer,
};
use crate::mcp_toolsets_and_sessions::error::{NO_SELECTORS, TERMINATE_FORBIDDEN, VIEW_FORBIDDEN};
use crate::mcp_toolsets_and_sessions::models::{
    MCPGatewaySessionsResponse, SessionsTerminateResponse,
};
use betterlite_server_base::auth_context::AuthContext;

const SESSIONS_URI: &str = "/v1/mcp/sessions";

#[rstest]
#[case::admin(Some(admin()), true)]
#[case::viewer(Some(viewer()), true)]
#[case::user(Some(user()), false)]
#[case::no_role(Some(no_role()), false)]
#[case::anonymous(None, false)]
#[tokio::test]
async fn session_get_requires_admin_view(
    #[case] caller: Option<AuthContext>,
    #[case] allowed: bool,
) {
    let fixture = SessionFixture::new();
    let reply = call(fixture.router(), get(SESSIONS_URI, caller.as_ref())).await;
    if allowed {
        assert_eq!(reply.status(), StatusCode::OK);
        assert_eq!(reply.json::<MCPGatewaySessionsResponse>(), session_report());
        assert_eq!(fixture.journal(), vec![String::from("sessions.report")]);
        return;
    }
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(reply.detail()["error"], VIEW_FORBIDDEN);
    assert!(fixture.journal().is_empty());
}

#[rstest]
#[case::viewer(Some(viewer()), false)]
#[case::user(Some(user()), false)]
#[case::no_role(Some(no_role()), false)]
#[case::anonymous(None, false)]
#[case::admin(Some(admin()), true)]
#[tokio::test]
async fn session_delete_requires_full_admin(
    #[case] caller: Option<AuthContext>,
    #[case] allowed: bool,
) {
    let fixture = SessionFixture::new();
    let uri = format!("{SESSIONS_URI}?user_id=test-user");
    let reply = call(fixture.router(), delete(&uri, caller.as_ref())).await;
    if allowed {
        assert_eq!(reply.status(), StatusCode::OK);
        assert_eq!(
            reply.json::<SessionsTerminateResponse>(),
            terminate_response()
        );
        assert_eq!(
            fixture.calls(),
            vec![(None, Some(String::from("test-user")))]
        );
        return;
    }
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(reply.detail()["error"], TERMINATE_FORBIDDEN);
    assert!(fixture.calls().is_empty());
}

#[rstest]
#[case::no_query(SESSIONS_URI)]
#[case::unrelated_parameter("/v1/mcp/sessions?unexpected=1")]
#[tokio::test]
async fn session_delete_no_selectors_400(#[case] uri: &str) {
    let fixture = SessionFixture::new();
    let reply = call(fixture.router(), delete(uri, Some(&admin()))).await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(reply.detail()["error"], NO_SELECTORS);
    assert!(fixture.calls().is_empty());
}

#[rstest]
#[case::prefix_only("/v1/mcp/sessions?session_id_prefix=1234567", Some(admin()))]
#[case::prefix_and_user(
    "/v1/mcp/sessions?session_id_prefix=1234567&user_id=test-user",
    Some(admin())
)]
#[case::non_admin_prefix("/v1/mcp/sessions?session_id_prefix=1234567", Some(user()))]
#[tokio::test]
async fn session_delete_prefix_too_short_422(
    #[case] uri: &str,
    #[case] caller: Option<AuthContext>,
) {
    let fixture = SessionFixture::new();
    let reply = call(fixture.router(), delete(uri, caller.as_ref())).await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.issues(),
        vec![TestIssue {
            kind: String::from("string_too_short"),
            loc: vec![String::from("query"), String::from("session_id_prefix")],
            msg: String::from("String should have at least 8 characters"),
        }]
    );
    assert!(fixture.calls().is_empty());
}

#[tokio::test]
async fn session_delete_prefix_boundary_8_characters_terminates() {
    let fixture = SessionFixture::new();
    let reply = call(
        fixture.router(),
        delete(
            &format!("{SESSIONS_URI}?session_id_prefix=12345678"),
            Some(&admin()),
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(
        fixture.calls(),
        vec![(Some(String::from("12345678")), None)]
    );
    let repeated = call(
        fixture.router(),
        delete(
            &format!("{SESSIONS_URI}?session_id_prefix=1234567&session_id_prefix=12345678"),
            Some(&admin()),
        ),
    )
    .await;
    assert_eq!(
        repeated.status(),
        StatusCode::OK,
        "a repeated parameter keeps its last value"
    );
    assert_eq!(
        fixture.calls().last(),
        Some(&(Some(String::from("12345678")), None))
    );
}

#[tokio::test]
async fn session_delete_user_id_empty_422() {
    let fixture = SessionFixture::new();
    let reply = call(
        fixture.router(),
        delete(&format!("{SESSIONS_URI}?user_id="), Some(&admin())),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.issues(),
        vec![TestIssue {
            kind: String::from("string_too_short"),
            loc: vec![String::from("query"), String::from("user_id")],
            msg: String::from("String should have at least 1 character"),
        }]
    );
    assert!(fixture.calls().is_empty());
}

#[tokio::test]
async fn session_delete_user_id_boundary_1_character_terminates() {
    let fixture = SessionFixture::new();
    let reply = call(
        fixture.router(),
        delete(&format!("{SESSIONS_URI}?user_id=u"), Some(&admin())),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(fixture.calls(), vec![(None, Some(String::from("u")))]);
}

#[tokio::test]
async fn session_delete_both_selectors_terminate() {
    let fixture = SessionFixture::new();
    let reply = call(
        fixture.router(),
        delete(
            &format!("{SESSIONS_URI}?session_id_prefix=12345678&user_id=test-user"),
            Some(&admin()),
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(
        reply.json::<SessionsTerminateResponse>(),
        terminate_response()
    );
    assert_eq!(
        fixture.calls(),
        vec![(
            Some(String::from("12345678")),
            Some(String::from("test-user"))
        )]
    );
}
