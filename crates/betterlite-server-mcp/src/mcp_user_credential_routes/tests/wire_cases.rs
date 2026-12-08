use axum::http::StatusCode;

use super::support::{
    ADMIN, BYOK_SERVER, Harness, MEMBER, PLAIN_SERVER, byok_uri, call, context, get, oauth_uri,
    post, status_uri, user_list_uri,
};
use crate::mcp_user_credential_routes::router::{
    OAUTH_CREDENTIAL_PATH, OAUTH_STATUS_PATH, SERVER_CREDENTIALS_PATH, USER_CREDENTIAL_PATH,
    USER_CREDENTIALS_PATH,
};

#[test]
fn the_routes_use_the_litellm_paths() {
    assert_eq!(
        USER_CREDENTIAL_PATH,
        "/v1/mcp/server/{server_id}/user-credential"
    );
    assert_eq!(
        OAUTH_CREDENTIAL_PATH,
        "/v1/mcp/server/{server_id}/oauth-user-credential"
    );
    assert_eq!(
        OAUTH_STATUS_PATH,
        "/v1/mcp/server/{server_id}/oauth-user-credential/status"
    );
    assert_eq!(USER_CREDENTIALS_PATH, "/v1/mcp/user-credentials");
    assert_eq!(
        SERVER_CREDENTIALS_PATH,
        "/v1/mcp/server/{server_id}/user-credentials"
    );
}

#[tokio::test]
async fn the_byok_response_has_the_two_litellm_fields() {
    let reply = call(
        Harness::new().router(),
        post(
            &byok_uri("srv-byok"),
            Some(&context(MEMBER)),
            r#"{"credential":"secret"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(
        reply.text(),
        r#"{"server_id":"srv-byok","has_credential":true}"#
    );
}

#[tokio::test]
async fn the_status_response_has_the_five_litellm_fields_with_nulls() {
    let reply = call(
        Harness::new().router(),
        get(&status_uri("srv-plain"), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(
        reply.text(),
        r#"{"server_id":"srv-plain","has_credential":false,"expires_at":null,"is_expired":false,"connected_at":null}"#
    );
}

#[tokio::test]
async fn the_user_list_item_has_the_seven_litellm_fields() {
    let harness = Harness::new().with_batch(vec![("srv-byok", BYOK_SERVER)]);
    harness
        .store()
        .seed_oauth("admin-1", "srv-byok", None, None);
    let reply = call(
        harness.router(),
        get(&user_list_uri(), Some(&context(ADMIN))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(
        reply.text(),
        r#"[{"server_id":"srv-byok","server_name":"Byok Server","alias":"byok","credential_type":"oauth2","has_credential":true,"expires_at":null,"connected_at":null}]"#
    );
}

#[tokio::test]
async fn no_submitted_secret_appears_in_a_response() {
    let harness = Harness::new().for_server(PLAIN_SERVER);
    let app = harness.router();
    let byok = call(
        app.clone(),
        post(
            &byok_uri("srv-plain"),
            Some(&context(MEMBER)),
            r#"{"credential":"sk-byok-secret"}"#,
        ),
    )
    .await;
    assert_eq!(byok.status(), StatusCode::BAD_REQUEST);
    let oauth = call(
        app,
        post(
            &oauth_uri("srv-plain"),
            Some(&context(MEMBER)),
            r#"{"access_token":"sk-access-secret","refresh_token":"sk-refresh-secret"}"#,
        ),
    )
    .await;
    assert_eq!(oauth.status(), StatusCode::OK);
    assert!(!byok.text().contains("sk-byok-secret"));
    assert!(!oauth.text().contains("sk-access-secret"));
    assert!(!oauth.text().contains("sk-refresh-secret"));
}

#[tokio::test]
async fn the_paths_refuse_other_methods() {
    let harness = Harness::new();
    let app = harness.router();
    let read = call(
        app.clone(),
        get(&byok_uri("srv-byok"), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(read.status(), StatusCode::METHOD_NOT_ALLOWED);
    let write = call(
        app,
        post(&status_uri("srv-plain"), Some(&context(MEMBER)), "{}"),
    )
    .await;
    assert_eq!(write.status(), StatusCode::METHOD_NOT_ALLOWED);
}
