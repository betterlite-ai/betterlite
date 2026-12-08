#![cfg(test)]

use axum::http::{HeaderMap, StatusCode};
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;

use super::{Subject, SubjectCall, resolve_authorization_user};
use crate::mcp::auth_flows::RequestBase;
use crate::mcp::auth_flows::tests::testing::{
    CLIENT_REDIRECT, FakeRequestBase, FakeUsers, FixtureSetup as _, flow_server, location,
};
use crate::mcp::dcr_flows::tests::testing::{PROXY_BASE, SERVER, request};
use crate::mcp::oauth_routes::ports::{FlowError, RequestParts};

fn subject_call<'flow>(
    users: &'flow FakeUsers,
    request: &'flow RequestParts,
    server: &'flow MCPServer,
    base: &'flow FakeRequestBase,
    state: &'flow str,
) -> SubjectCall<'flow, FakeUsers> {
    let base_url: &dyn RequestBase = base;
    SubjectCall {
        users,
        base_url,
        request,
        server,
        redirect_uri: CLIENT_REDIRECT,
        state,
        enforce_binding: false,
    }
}

#[tokio::test]
async fn no_session_redirects_to_the_login() {
    let users = FakeUsers::default();
    let base = FakeRequestBase::new(PROXY_BASE);
    let server = flow_server("");
    let request = request();
    let call = subject_call(&users, &request, &server, &base, "client-state");
    let subject = resolve_authorization_user(&call)
        .await
        .expect("an unknown user is sent to the login");
    let Subject::Redirect(reply) = subject else {
        panic!("the subject is a redirect");
    };
    assert_eq!(reply.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        location(&reply),
        format!("{PROXY_BASE}/sso/key/generate?return_to=%2Fmcp%2Fauthorize")
    );
    assert_eq!(users.calls.entries(), vec!["session".to_owned()]);
}

#[tokio::test]
async fn the_session_user_is_the_subject() {
    let mut users = FakeUsers::default();
    users = users.with_setup(|configured| {
        configured.session = Some("user-1".to_owned());
    });
    users = users.with_setup(|configured| {
        configured.reachable = true;
    });
    let base = FakeRequestBase::new(PROXY_BASE);
    let server = flow_server("");
    let request = request();
    let call = subject_call(&users, &request, &server, &base, "client-state");
    let subject = resolve_authorization_user(&call)
        .await
        .expect("the session user reaches the server");
    let Subject::User(user_id) = subject else {
        panic!("the subject is a user");
    };
    assert_eq!(user_id, "user-1");
    assert_eq!(
        users.calls.entries(),
        vec!["session".to_owned(), format!("reach user-1 {SERVER}"),]
    );
}

#[tokio::test]
async fn a_denied_gateway_credential_skips_the_session() {
    let mut users = FakeUsers::default();
    users = users.with_setup(|configured| {
        configured.gateway_credential = Some(());
    });
    let base = FakeRequestBase::new(PROXY_BASE);
    let server = flow_server("");
    let request = request();
    let mut call = subject_call(&users, &request, &server, &base, "client-state");
    call.enforce_binding = true;
    let subject = resolve_authorization_user(&call)
        .await
        .expect("the denial is a redirect");
    let Subject::Redirect(reply) = subject else {
        panic!("the subject is a redirect");
    };
    assert_eq!(reply.status, StatusCode::FOUND);
    assert!(location(&reply).starts_with(&format!("{CLIENT_REDIRECT}?error=access_denied")));
    assert_eq!(
        users.calls.entries(),
        vec![
            "uses_gateway".to_owned(),
            format!("credential_user {SERVER}"),
        ]
    );
}

#[tokio::test]
async fn the_gateway_credential_user_is_the_subject() {
    let mut users = FakeUsers::default();
    users = users.with_setup(|configured| {
        configured.gateway_credential = Some(());
    });
    users = users.with_setup(|configured| {
        configured.credential_user = Some("user-7".to_owned());
    });
    users = users.with_setup(|configured| {
        configured.session = Some("user-9".to_owned());
    });
    users = users.with_setup(|configured| {
        configured.reachable = true;
    });
    let base = FakeRequestBase::new(PROXY_BASE);
    let server = flow_server("");
    let request = request();
    let mut call = subject_call(&users, &request, &server, &base, "client-state");
    call.enforce_binding = true;
    let subject = resolve_authorization_user(&call)
        .await
        .expect("the credential user reaches the server");
    let Subject::User(user_id) = subject else {
        panic!("the subject is a user");
    };
    assert_eq!(user_id, "user-7");
    assert_eq!(
        users.calls.entries(),
        vec![
            "uses_gateway".to_owned(),
            format!("credential_user {SERVER}"),
            format!("reach user-7 {SERVER}"),
        ]
    );
}

#[tokio::test]
async fn enforce_binding_without_a_credential_mode_uses_the_session() {
    let mut users = FakeUsers::default();
    users = users.with_setup(|configured| {
        configured.session = Some("user-2".to_owned());
    });
    users = users.with_setup(|configured| {
        configured.reachable = true;
    });
    let base = FakeRequestBase::new(PROXY_BASE);
    let server = flow_server("");
    let request = request();
    let mut call = subject_call(&users, &request, &server, &base, "client-state");
    call.enforce_binding = true;
    let subject = resolve_authorization_user(&call)
        .await
        .expect("the session user reaches the server");
    let Subject::User(user_id) = subject else {
        panic!("the subject is a user");
    };
    assert_eq!(user_id, "user-2");
    assert_eq!(
        users.calls.entries(),
        vec![
            "uses_gateway".to_owned(),
            "session".to_owned(),
            format!("reach user-2 {SERVER}"),
        ]
    );
}

#[tokio::test]
async fn an_unreachable_user_is_access_denied_without_state() {
    let mut users = FakeUsers::default();
    users = users.with_setup(|configured| {
        configured.session = Some("user-1".to_owned());
    });
    let base = FakeRequestBase::new(PROXY_BASE);
    let server = flow_server("");
    let request = request();
    let call = subject_call(&users, &request, &server, &base, "");
    let subject = resolve_authorization_user(&call)
        .await
        .expect("the denial is a redirect");
    let Subject::Redirect(reply) = subject else {
        panic!("the subject is a redirect");
    };
    let denied_location = location(&reply);
    assert!(denied_location.starts_with(&format!("{CLIENT_REDIRECT}?error=access_denied")));
    assert!(!denied_location.contains("state="));
}

#[tokio::test]
async fn access_denied_names_the_alias() {
    let mut users = FakeUsers::default();
    users = users.with_setup(|configured| {
        configured.session = Some("user-1".to_owned());
    });
    let base = FakeRequestBase::new(PROXY_BASE);
    let mut server = flow_server("");
    server.fields.alias = Some("Friendly".to_owned());
    server.fields.server_name = Some("Tool Name".to_owned());
    let request = request();
    let call = subject_call(&users, &request, &server, &base, "client-state");
    let subject = resolve_authorization_user(&call)
        .await
        .expect("the denial is a redirect");
    let Subject::Redirect(reply) = subject else {
        panic!("the subject is a redirect");
    };
    assert!(location(&reply).contains("MCP+server+%27Friendly%27"));
}

#[tokio::test]
async fn access_denied_names_the_server_name_without_an_alias() {
    let mut users = FakeUsers::default();
    users = users.with_setup(|configured| {
        configured.session = Some("user-1".to_owned());
    });
    let base = FakeRequestBase::new(PROXY_BASE);
    let mut server = flow_server("");
    server.fields.server_name = Some("Tool Name".to_owned());
    let request = request();
    let call = subject_call(&users, &request, &server, &base, "client-state");
    let subject = resolve_authorization_user(&call)
        .await
        .expect("the denial is a redirect");
    let Subject::Redirect(reply) = subject else {
        panic!("the subject is a redirect");
    };
    assert!(location(&reply).contains("MCP+server+%27Tool+Name%27"));
}

#[tokio::test]
async fn a_reachability_error_is_returned() {
    let mut users = FakeUsers::default();
    users = users.with_setup(|configured| {
        configured.session = Some("user-1".to_owned());
    });
    users = users.with_setup(|configured| {
        configured.reach_error = Some(FlowError {
            status: StatusCode::SERVICE_UNAVAILABLE,
            detail: Json::Text("the user store is down".to_owned()),
        });
    });
    let base = FakeRequestBase::new(PROXY_BASE);
    let server = flow_server("");
    let request = request();
    let call = subject_call(&users, &request, &server, &base, "client-state");
    let Err(error) = resolve_authorization_user(&call).await else {
        panic!("a 5xx failure is not hidden");
    };
    assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn the_login_redirect_keeps_the_request_query() {
    let users = FakeUsers::default();
    let base = FakeRequestBase::new(PROXY_BASE);
    let server = flow_server("");
    let request = RequestParts {
        method: "GET".to_owned(),
        uri: "/mcp/authorize?server_id=test-oauth-1"
            .parse()
            .expect("the uri parses"),
        headers: HeaderMap::new(),
        client_ip: None,
    };
    let call = subject_call(&users, &request, &server, &base, "client-state");
    let subject = resolve_authorization_user(&call)
        .await
        .expect("an unknown user is sent to the login");
    let Subject::Redirect(reply) = subject else {
        panic!("the subject is a redirect");
    };
    assert_eq!(
        location(&reply),
        format!(
            "{PROXY_BASE}/sso/key/generate?return_to=%2Fmcp%2Fauthorize%3Fserver_id%3Dtest-oauth-1"
        )
    );
}

#[tokio::test]
async fn an_empty_credential_user_falls_back_to_the_session() {
    let mut users = FakeUsers::default();
    users = users.with_setup(|configured| {
        configured.gateway_credential = Some(());
    });
    users = users.with_setup(|configured| {
        configured.credential_user = Some(String::new());
    });
    users = users.with_setup(|configured| {
        configured.session = Some("user-1".to_owned());
    });
    users = users.with_setup(|configured| {
        configured.reachable = true;
    });
    let base = FakeRequestBase::new(PROXY_BASE);
    let server = flow_server("");
    let request = request();
    let mut call = subject_call(&users, &request, &server, &base, "client-state");
    call.enforce_binding = true;
    let subject = resolve_authorization_user(&call)
        .await
        .expect("the session user reaches the server");
    let Subject::User(user_id) = subject else {
        panic!("the subject is a user");
    };
    assert_eq!(user_id, "user-1");
    assert_eq!(
        users.calls.entries(),
        vec![
            "uses_gateway".to_owned(),
            format!("credential_user {SERVER}"),
            "session".to_owned(),
            format!("reach user-1 {SERVER}"),
        ]
    );
}
