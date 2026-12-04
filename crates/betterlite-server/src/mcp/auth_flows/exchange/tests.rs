#![cfg(test)]

use axum::http::StatusCode;
use betterlite_mcp::gateway_dcr::oauth_error::OauthErrorCode;
use betterlite_mcp::oauth_identity_binding::{BindingDenied, RejectionCode};
use betterlite_mcp::oauth_state::sealed::seal_bridge_code;
use betterlite_models::decisions::Json;

use crate::mcp::auth_flows::tests::testing::{
    FakeBinding, FakeBridge, FakeForm, FakeTokens, FixtureSetup, World, bridge_callback_server,
    enforced, field, flow_server, header_value, json_body, oauth_error, stored_client_server,
    token_args,
};
use crate::mcp::dcr_flows::shared::endpoint_not_configured_detail;
use crate::mcp::dcr_flows::tests::testing::{
    FakeFaults, PROXY_BASE, SERVER, json, request, server as dcr_server, store_failure,
    transport_failure, upstream,
};
use crate::mcp::oauth_routes::ports::{FlowError, FlowReply, TokenArgs};

async fn exchange(world: &World, args: TokenArgs<'_>) -> Result<FlowReply, FlowError> {
    world.flows().exchange_token_with_server(args).await
}

fn sealed_code(world: &World, user: &str) -> String {
    seal_bridge_code(
        "upstream-code",
        user,
        SERVER,
        Some("nonce-1"),
        &world.cipher,
    )
}

#[tokio::test]
async fn a_code_exchange_returns_the_upstream_token() {
    let plain = flow_server("");
    let request = request();
    let args = token_args(&request, &plain);
    let mut world = World::default();
    world = world.with_setup(|configured| { configured.form = FakeForm::default().with_body(
        r#"{"access_token":"up-1","token_type":"Bearer","expires_in":3600,"refresh_token":"r-1","scope":"read write","extra":"dropped"}"#,
    ); });
    let reply = exchange(&world, args)
        .await
        .expect("the upstream token is relayed");
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        header_value(&reply, "cache-control"),
        Some("no-store".to_owned())
    );
    assert_eq!(header_value(&reply, "pragma"), Some("no-cache".to_owned()));
    let body = json_body(&reply);
    assert_eq!(field(&body, "access_token"), Json::Text("up-1".to_owned()));
    assert_eq!(field(&body, "expires_in"), json("3600"));
    assert_eq!(field(&body, "refresh_token"), Json::Text("r-1".to_owned()));
    assert_eq!(field(&body, "scope"), Json::Text("read write".to_owned()));
    assert_eq!(field(&body, "extra"), Json::Null);
}

#[tokio::test]
async fn the_reply_debug_hides_the_token_values() {
    let plain = flow_server("");
    let request = request();
    let args = token_args(&request, &plain);
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body(
            r#"{"access_token":"up-access-secret","refresh_token":"up-refresh-secret"}"#,
        );
    });
    let reply = exchange(&world, args).await.expect("the token is relayed");
    let rendered = format!("{reply:?}");
    assert!(rendered.contains("Token(<redacted>)"));
    assert!(!rendered.contains("up-access-secret"));
    assert!(!rendered.contains("up-refresh-secret"));
}

#[tokio::test]
async fn the_minted_reply_debug_hides_the_envelope_values() {
    let bridge = bridge_callback_server();
    let request = request();
    let mut world = World::default();
    let sealed = sealed_code(&world, "user-1");
    world = world.with_setup(|configured| {
        configured.form =
            FakeForm::default().with_body(r#"{"access_token":"up-1","refresh_token":"up-r"}"#);
    });
    let mut args = token_args(&request, &bridge);
    args.code = Some(&sealed);
    let reply = exchange(&world, args)
        .await
        .expect("the envelope is minted");
    let rendered = format!("{reply:?}");
    assert!(rendered.contains("Token(<redacted>)"));
    assert!(!rendered.contains("bridge-access"));
    assert!(!rendered.contains("bridge-refresh"));
}

#[tokio::test]
async fn a_non_text_token_type_is_answered_as_bearer() {
    let plain = flow_server("");
    let request = request();
    let args = token_args(&request, &plain);
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.form =
            FakeForm::default().with_body(r#"{"access_token":"up-1","token_type":42}"#);
    });
    let reply = exchange(&world, args).await.expect("the token is relayed");
    assert_eq!(
        field(&json_body(&reply), "token_type"),
        Json::Text("Bearer".to_owned())
    );
}

#[tokio::test]
async fn the_form_carries_the_code_and_the_gateway_callback() {
    let plain = flow_server("");
    let request = request();
    let args = token_args(&request, &plain);
    let world = World::default();
    exchange(&world, args)
        .await
        .expect("the default upstream reply is relayed");
    let calls = world.form.recorded();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].url, "https://idp.example.test/token");
    assert_eq!(
        calls[0].headers,
        vec![("Accept".to_owned(), "application/json".to_owned())]
    );
    assert_eq!(
        calls[0].form,
        vec![
            ("grant_type".to_owned(), "authorization_code".to_owned()),
            ("code".to_owned(), "raw-code".to_owned()),
            ("redirect_uri".to_owned(), format!("{PROXY_BASE}/callback")),
            ("client_id".to_owned(), "caller-client".to_owned()),
        ]
    );
    assert_eq!(
        world.binding.calls.entries(),
        vec!["bind authorization_code".to_owned()]
    );
}

#[tokio::test]
async fn a_token_without_token_type_gets_bearer() {
    let plain = flow_server("");
    let request = request();
    let args = token_args(&request, &plain);
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body(r#"{"access_token":"up-1"}"#);
    });
    let reply = exchange(&world, args).await.expect("the token is relayed");
    let body = json_body(&reply);
    assert_eq!(field(&body, "token_type"), Json::Text("Bearer".to_owned()));
    assert_eq!(field(&body, "expires_in"), Json::Null);
    assert_eq!(field(&body, "refresh_token"), Json::Null);
    assert_eq!(field(&body, "scope"), Json::Null);
}

#[tokio::test]
async fn a_null_expires_in_is_omitted() {
    let plain = flow_server("");
    let request = request();
    let args = token_args(&request, &plain);
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.form =
            FakeForm::default().with_body(r#"{"access_token":"up-1","expires_in":null}"#);
    });
    let reply = exchange(&world, args).await.expect("the token is relayed");
    let body = json_body(&reply);
    assert_eq!(field(&body, "expires_in"), Json::Null);
    let Json::Object(fields) = &body else {
        panic!("the reply body is an object");
    };
    assert_eq!(fields.len(), 2);
}

#[tokio::test]
async fn a_body_without_an_access_token_is_a_protocol_fault() {
    let plain = flow_server("");
    let request = request();
    let args = token_args(&request, &plain);
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body(r#"{"token_type":"Bearer"}"#);
    });
    let reply = exchange(&world, args)
        .await
        .expect("the fault is the reply");
    assert_eq!(reply.status, StatusCode::BAD_GATEWAY);
    assert_eq!(
        json_body(&reply),
        Json::Text("the upstream token response has no usable access_token".to_owned())
    );
}

#[tokio::test]
async fn a_non_json_body_is_a_protocol_fault() {
    let plain = flow_server("");
    let request = request();
    let args = token_args(&request, &plain);
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body("not json");
    });
    let reply = exchange(&world, args)
        .await
        .expect("the fault is the reply");
    assert_eq!(reply.status, StatusCode::BAD_GATEWAY);
    assert_eq!(
        json_body(&reply),
        Json::Text("the upstream token response is not valid JSON".to_owned())
    );
    assert_eq!(
        world.faults.calls.entries(),
        vec!["protocol_fault the upstream token response is not valid JSON".to_owned()]
    );
}

#[tokio::test]
async fn an_upstream_rejection_is_rendered() {
    let plain = flow_server("");
    let request = request();
    let args = token_args(&request, &plain);
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.faults = FakeFaults::default().token_rejecting(401, Json::Text("no".to_owned()));
    });
    world = world.with_setup(|configured| {
        configured.form =
            FakeForm::default().with_reply(upstream(401, r#"{"error":"invalid_client"}"#));
    });
    let reply = exchange(&world, args)
        .await
        .expect("the refusal is the reply");
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(json_body(&reply), Json::Text("no".to_owned()));
    assert_eq!(
        world.faults.calls.entries(),
        vec![format!("token_reject 401 CallerSupplied {SERVER}")]
    );
}

#[tokio::test]
async fn a_transport_failure_is_a_bad_gateway() {
    let plain = flow_server("");
    let request = request();
    let args = token_args(&request, &plain);
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_failure(transport_failure("connection reset"));
    });
    let error = exchange(&world, args)
        .await
        .expect_err("a dead upstream is a 502");
    assert_eq!(error.status, StatusCode::BAD_GATEWAY);
    assert_eq!(error.detail, Json::Text("connection reset".to_owned()));
}

#[tokio::test]
async fn an_unsupported_grant_is_refused() {
    let plain = flow_server("");
    let request = request();
    let mut args = token_args(&request, &plain);
    args.grant_type = "client_credentials";
    let world = World::default();
    let error = exchange(&world, args)
        .await
        .expect_err("only the two grant types are served");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        Json::Text("Unsupported grant_type".to_owned())
    );
    assert!(world.form.recorded().is_empty());
    assert!(world.join.calls.entries().is_empty());
}

#[tokio::test]
async fn a_non_oauth_server_is_refused() {
    let plain = dcr_server(SERVER, "");
    let request = request();
    let args = token_args(&request, &plain);
    let world = World::default();
    let error = exchange(&world, args)
        .await
        .expect_err("a server without an OAuth flow is refused");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        field(&error.detail, "error"),
        Json::Text("server_not_oauth2".to_owned())
    );
    assert_eq!(
        field(&error.detail, "message"),
        Json::Text(
            "MCP server 'test-oauth-1' does not use OAuth (auth_type=None). This server does not support the authorization-code flow; it has no client_id, authorize, token, or registration endpoint. Access is controlled by the server's configured auth_type and access groups"
                .to_owned()
        )
    );
}

#[tokio::test]
async fn a_missing_token_url_answers_the_endpoint_detail() {
    let mut plain = flow_server("");
    plain.fields.token_url = None;
    plain.fields.configured_token_url = None;
    let expected = endpoint_not_configured_detail(
        &plain,
        "token url",
        "set Token URL manually",
        "set Issuer to discover it from the identity provider (RFC 8414)",
    );
    let request = request();
    let args = token_args(&request, &plain);
    let world = World::default();
    let error = exchange(&world, args)
        .await
        .expect_err("no token url is a 400");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(error.detail, Json::Text(expected));
    assert_eq!(world.join.calls.entries(), vec![format!("join {SERVER}")]);
}

#[tokio::test]
async fn a_stored_client_is_sent_as_basic_auth() {
    let plain = stored_client_server("");
    let request = request();
    let args = token_args(&request, &plain);
    let world = World::default();
    exchange(&world, args).await.expect("the token is relayed");
    let calls = world.form.recorded();
    assert_eq!(
        calls[0].headers,
        vec![
            ("Accept".to_owned(), "application/json".to_owned()),
            (
                "Authorization".to_owned(),
                "Basic c2VydmVyLWNsaWVudDpzZXJ2ZXItc2VjcmV0".to_owned()
            ),
        ]
    );
    assert_eq!(
        calls[0].form,
        vec![
            ("grant_type".to_owned(), "authorization_code".to_owned()),
            ("code".to_owned(), "raw-code".to_owned()),
            ("redirect_uri".to_owned(), format!("{PROXY_BASE}/callback")),
        ]
    );
}

#[tokio::test]
async fn the_bridge_refresh_invalid_grant_is_remapped() {
    let bridge = bridge_callback_server();
    let request = request();
    let mut args = token_args(&request, &bridge);
    args.grant_type = "refresh_token";
    args.refresh_token = Some("sealed-envelope");
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.faults = FakeFaults::default()
            .token_rejecting(400, Json::Text("upstream text".to_owned()))
            .with_invalid_grant();
    });
    world = world.with_setup(|configured| {
        configured.form =
            FakeForm::default().with_reply(upstream(400, r#"{"error":"invalid_grant"}"#));
    });
    let reply = exchange(&world, args).await.expect("the remap is a reply");
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let body = json_body(&reply);
    assert_eq!(
        field(&body, "error"),
        Json::Text("invalid_grant".to_owned())
    );
    assert_eq!(
        field(&body, "error_description"),
        Json::Text(
            "the refresh credential is not a valid, live refresh envelope for this server; re-run authorization_code to obtain a new one"
                .to_owned()
        )
    );
}

#[tokio::test]
async fn a_plain_refresh_keeps_the_upstream_rejection() {
    let plain = flow_server("");
    let request = request();
    let mut args = token_args(&request, &plain);
    args.grant_type = "refresh_token";
    args.refresh_token = Some("rt-1");
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.faults = FakeFaults::default()
            .token_rejecting(401, Json::Text("raw upstream".to_owned()))
            .with_invalid_grant();
    });
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_reply(upstream(401, "{}"));
    });
    let reply = exchange(&world, args)
        .await
        .expect("the refusal is the reply");
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(json_body(&reply), Json::Text("raw upstream".to_owned()));
    assert!(world.binding.seen_calls().is_empty());
}

#[tokio::test]
async fn enforce_binding_checks_the_refresh_ownership_before_the_upstream() {
    let plain = enforced(flow_server(""));
    let request = request();
    let mut args = token_args(&request, &plain);
    args.grant_type = "refresh_token";
    args.refresh_token = Some("rt-1");
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.users.extracted = Some("user-1".to_owned());
    });
    world = world.with_setup(|configured| {
        configured.form =
            FakeForm::default().with_body(r#"{"access_token":"up-1","id_token":"up-id"}"#);
    });
    let reply = exchange(&world, args)
        .await
        .expect("the refresh is relayed");
    assert_eq!(reply.status, StatusCode::OK);
    let seen = world.binding.seen_calls();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].grant_type, "refresh_token");
    assert!(seen[0].token_fields.is_empty());
    assert_eq!(seen[0].refresh_ownership.as_deref(), Some("presented"));
    assert_eq!(seen[0].user_id.as_deref(), Some("user-1"));
    assert_eq!(seen[1].token_fields, vec!["id_token".to_owned()]);
    assert_eq!(seen[1].user_id.as_deref(), Some("user-1"));
}

#[tokio::test]
async fn a_binding_denial_returns_the_five_key_detail() {
    let plain = flow_server("");
    let request = request();
    let args = token_args(&request, &plain);
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.binding = FakeBinding::denying(BindingDenied {
            code: RejectionCode::PrincipalMismatch,
            description: "the token belongs to someone else".to_owned(),
            server_id: SERVER.to_owned(),
        });
    });
    let error = exchange(&world, args)
        .await
        .expect_err("a denial is an error reply");
    assert_eq!(error.status, StatusCode::FORBIDDEN);
    assert_eq!(
        field(&error.detail, "error"),
        Json::Text("oauth_principal_mismatch".to_owned())
    );
    assert_eq!(
        field(&error.detail, "error_description"),
        Json::Text("the token belongs to someone else".to_owned())
    );
    assert_eq!(
        field(&error.detail, "server_id"),
        Json::Text(SERVER.to_owned())
    );
    assert_eq!(
        field(&error.detail, "credential_owner"),
        Json::Text("caller".to_owned())
    );
    assert_eq!(field(&error.detail, "credential_stored"), Json::Bool(false));
}

#[tokio::test]
async fn token_validation_rejects_a_mismatch() {
    let plain = flow_server(r#","token_validation":{"audience":"api"}"#);
    let request = request();
    let args = token_args(&request, &plain);
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.form =
            FakeForm::default().with_body(r#"{"access_token":"up-1","audience":"other"}"#);
    });
    let error = exchange(&world, args)
        .await
        .expect_err("the audience mismatch is refused");
    assert_eq!(error.status, StatusCode::FORBIDDEN);
    assert_eq!(
        field(&error.detail, "error"),
        Json::Text("token_validation_failed".to_owned())
    );
    assert_eq!(
        field(&error.detail, "field"),
        Json::Text("audience".to_owned())
    );
    assert_eq!(
        field(&error.detail, "message"),
        Json::Text("OAuth token rejected: 'audience' = 'other', expected 'api'".to_owned())
    );
}

#[tokio::test]
async fn token_validation_accepts_a_match() {
    let plain = flow_server(r#","token_validation":{"audience":"api"}"#);
    let request = request();
    let args = token_args(&request, &plain);
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.form =
            FakeForm::default().with_body(r#"{"access_token":"up-1","audience":"api"}"#);
    });
    let reply = exchange(&world, args)
        .await
        .expect("the token passes the rules");
    assert_eq!(reply.status, StatusCode::OK);
}

#[tokio::test]
async fn empty_token_validation_rules_are_skipped() {
    let plain = flow_server(r#","token_validation":{}"#);
    let request = request();
    let args = token_args(&request, &plain);
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body(r#"{"access_token":"up-1"}"#);
    });
    let reply = exchange(&world, args)
        .await
        .expect("an empty rule set checks nothing");
    assert_eq!(reply.status, StatusCode::OK);
}

#[tokio::test]
async fn token_validation_on_a_non_object_body_is_forbidden() {
    let plain = flow_server(r#","token_validation":{"audience":"api"}"#);
    let request = request();
    let args = token_args(&request, &plain);
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body(r#"["up-1"]"#);
    });
    let error = exchange(&world, args)
        .await
        .expect_err("a list body has no audience");
    assert_eq!(error.status, StatusCode::FORBIDDEN);
    assert_eq!(
        field(&error.detail, "error"),
        Json::Text("token_validation_failed".to_owned())
    );
    assert_eq!(
        field(&error.detail, "field"),
        Json::Text("audience".to_owned())
    );
}

#[tokio::test]
async fn token_validation_accepts_a_matching_access_token_rule() {
    let plain = flow_server(r#","token_validation":{"access_token":"up-1"}"#);
    let request = request();
    let args = token_args(&request, &plain);
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.form =
            FakeForm::default().with_body(r#"{"access_token":"up-1","audience":"api"}"#);
    });
    let reply = exchange(&world, args)
        .await
        .expect("a matching access token rule succeeds");
    assert_eq!(reply.status, StatusCode::OK);
}

#[tokio::test]
async fn token_validation_redacts_an_access_token_mismatch() {
    let plain = flow_server(r#","token_validation":{"access_token":"expected-secret"}"#);
    let request = request();
    let args = token_args(&request, &plain);
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body(r#"{"access_token":"upstream-secret"}"#);
    });
    let error = exchange(&world, args)
        .await
        .expect_err("a mismatching token rule is refused");
    assert_eq!(error.status, StatusCode::FORBIDDEN);
    assert_eq!(
        field(&error.detail, "error"),
        Json::Text("token_validation_failed".to_owned())
    );
    assert_eq!(
        field(&error.detail, "field"),
        Json::Text("access_token".to_owned())
    );
    assert_eq!(
        field(&error.detail, "message"),
        Json::Text(
            "OAuth token rejected: 'access_token' = '[REDACTED]', expected '[REDACTED]'".to_owned()
        )
    );
    let Json::Object(detail) = error.detail else {
        panic!("a token validation failure returns an object detail");
    };
    assert!(!format!("{detail:?}").contains("upstream-secret"));
    assert!(!format!("{detail:?}").contains("expected-secret"));
}

#[tokio::test]
async fn a_sealed_identity_stores_the_token_for_its_user() {
    let plain = flow_server("");
    let request = request();
    let mut world = World::default();
    let sealed = sealed_code(&world, "user-1");
    world = world.with_setup(|configured| {
        configured.users.can_store = true;
    });
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body(
        r#"{"access_token":"up-1","expires_in":3600,"refresh_token":"r-1","scope":"read write"}"#,
    );
    });
    let mut args = token_args(&request, &plain);
    args.code = Some(&sealed);
    exchange(&world, args)
        .await
        .expect("the token is relayed and stored");
    let stores = world.tokens.recorded_stores();
    assert_eq!(stores.len(), 1);
    assert_eq!(stores[0].user_id, "user-1");
    assert_eq!(stores[0].access_token, "up-1");
    assert_eq!(stores[0].refresh_token.as_deref(), Some("r-1"));
    assert_eq!(stores[0].expires_in, Some(3600));
    assert_eq!(
        stores[0].scopes,
        Some(vec!["read".to_owned(), "write".to_owned()])
    );
    let warms = world.tokens.recorded_warms();
    assert_eq!(warms.len(), 1);
    assert_eq!(warms[0].access_token, "up-1");
    assert_eq!(warms[0].expires_in, Some(3600));
    assert_eq!(
        world.users.calls.entries(),
        vec![
            "extract".to_owned(),
            format!("can_store Some(\"user-1\") {SERVER}"),
        ]
    );
}

#[tokio::test]
async fn a_denied_storage_is_not_fatal() {
    let plain = flow_server("");
    let request = request();
    let mut world = World::default();
    let sealed = sealed_code(&world, "user-1");
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body(r#"{"access_token":"up-1"}"#);
    });
    let mut args = token_args(&request, &plain);
    args.code = Some(&sealed);
    let reply = exchange(&world, args)
        .await
        .expect("a denied store never fails the reply");
    assert_eq!(reply.status, StatusCode::OK);
    assert!(world.tokens.recorded_stores().is_empty());
    assert_eq!(
        world.users.calls.entries(),
        vec![
            "extract".to_owned(),
            format!("can_store Some(\"user-1\") {SERVER}"),
        ]
    );
}

#[tokio::test]
async fn a_storage_failure_is_not_fatal() {
    let plain = flow_server("");
    let request = request();
    let mut world = World::default();
    let sealed = sealed_code(&world, "user-1");
    world = world.with_setup(|configured| {
        configured.users.can_store = true;
    });
    world = world.with_setup(|configured| {
        configured.tokens = FakeTokens::store_failing(store_failure("db down"));
    });
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body(r#"{"access_token":"up-1"}"#);
    });
    let mut args = token_args(&request, &plain);
    args.code = Some(&sealed);
    let reply = exchange(&world, args)
        .await
        .expect("a failing store never fails the reply");
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(world.tokens.recorded_stores().len(), 1);
    assert!(world.tokens.recorded_warms().is_empty());
}

#[tokio::test]
async fn a_warm_failure_is_not_fatal() {
    let plain = flow_server("");
    let request = request();
    let mut world = World::default();
    let sealed = sealed_code(&world, "user-1");
    world = world.with_setup(|configured| {
        configured.users.can_store = true;
    });
    world = world.with_setup(|configured| {
        configured.tokens = FakeTokens::warm_failing(store_failure("cache down"));
    });
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body(r#"{"access_token":"up-1"}"#);
    });
    let mut args = token_args(&request, &plain);
    args.code = Some(&sealed);
    let reply = exchange(&world, args)
        .await
        .expect("a failing warm never fails the reply");
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(world.tokens.recorded_stores().len(), 1);
    assert_eq!(world.tokens.recorded_warms().len(), 1);
}

#[tokio::test]
async fn a_matching_credential_owner_stores_the_token() {
    let plain = flow_server("");
    let request = request();
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.users.extracted = Some("user-1".to_owned());
    });
    world = world.with_setup(|configured| {
        configured.users.credential_user = Some("user-1".to_owned());
    });
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body(r#"{"access_token":"up-1"}"#);
    });
    let args = token_args(&request, &plain);
    exchange(&world, args)
        .await
        .expect("the request user stores its own token");
    let stores = world.tokens.recorded_stores();
    assert_eq!(stores.len(), 1);
    assert_eq!(stores[0].user_id, "user-1");
    assert_eq!(
        world.users.calls.entries(),
        vec!["extract".to_owned(), format!("credential_user {SERVER}"),]
    );
}

#[tokio::test]
async fn a_mismatched_credential_owner_does_not_store() {
    let plain = flow_server("");
    let request = request();
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.users.extracted = Some("user-1".to_owned());
    });
    world = world.with_setup(|configured| {
        configured.users.credential_user = Some("user-2".to_owned());
    });
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body(r#"{"access_token":"up-1"}"#);
    });
    let args = token_args(&request, &plain);
    exchange(&world, args)
        .await
        .expect("a mismatched owner never fails the reply");
    assert!(world.tokens.recorded_stores().is_empty());
}

#[tokio::test]
async fn the_bridge_code_returns_the_minted_envelope() {
    let bridge = bridge_callback_server();
    let request = request();
    let mut world = World::default();
    let sealed = sealed_code(&world, "user-1");
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default()
            .with_body(r#"{"access_token":"up-1","expires_in":3600,"refresh_token":"up-r"}"#);
    });
    let mut args = token_args(&request, &bridge);
    args.code = Some(&sealed);
    let reply = exchange(&world, args)
        .await
        .expect("the envelope is minted");
    assert_eq!(reply.status, StatusCode::OK);
    let body = json_body(&reply);
    assert_eq!(
        field(&body, "access_token"),
        Json::Text("bridge-access".to_owned())
    );
    assert_eq!(field(&body, "token_type"), Json::Text("Bearer".to_owned()));
    assert_eq!(field(&body, "expires_in"), json("900"));
    assert_eq!(
        field(&body, "refresh_token"),
        Json::Text("bridge-refresh".to_owned())
    );
    assert!(world.tokens.recorded_stores().is_empty());
    let finished = world.bridge.finished_mints();
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].access_token.as_deref(), Some("up-1"));
}

#[tokio::test]
async fn the_bridge_identity_scopes_the_binding_and_nonce() {
    let bridge = bridge_callback_server();
    let request = request();
    let mut world = World::default();
    let sealed = sealed_code(&world, "user-1");
    world = world.with_setup(|configured| {
        configured.form =
            FakeForm::default().with_body(r#"{"access_token":"up-1","id_token":"up-id"}"#);
    });
    let mut args = token_args(&request, &bridge);
    args.code = Some(&sealed);
    exchange(&world, args)
        .await
        .expect("the envelope is minted");
    let seen = world.binding.seen_calls();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].user_id.as_deref(), Some("user-1"));
    assert_eq!(seen[0].expected_nonce.as_deref(), Some("nonce-1"));
    assert_eq!(seen[0].grant_type, "authorization_code");
    assert_eq!(seen[0].token_fields, vec!["id_token".to_owned()]);
}

#[tokio::test]
async fn the_bridge_finish_error_answers_the_client() {
    let bridge = bridge_callback_server();
    let request = request();
    let mut world = World::default();
    let sealed = sealed_code(&world, "user-1");
    world = world.with_setup(|configured| {
        configured.bridge = FakeBridge::default().finish_failing(oauth_error(
            400,
            OauthErrorCode::InvalidRequest,
            "cannot mint",
        ));
    });
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body(r#"{"access_token":"up-1"}"#);
    });
    let mut args = token_args(&request, &bridge);
    args.code = Some(&sealed);
    let reply = exchange(&world, args)
        .await
        .expect("the refusal is the reply");
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        header_value(&reply, "cache-control"),
        Some("no-store".to_owned())
    );
    let body = json_body(&reply);
    assert_eq!(
        field(&body, "error"),
        Json::Text("invalid_request".to_owned())
    );
    assert_eq!(
        field(&body, "error_description"),
        Json::Text("cannot mint".to_owned())
    );
}

#[tokio::test]
async fn the_refresh_scope_is_added_to_the_minted_body() {
    let bridge = bridge_callback_server();
    let request = request();
    let mut args = token_args(&request, &bridge);
    args.grant_type = "refresh_token";
    args.refresh_token = Some("sealed-envelope");
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.bridge = FakeBridge::default().with_upstream_scope("read");
    });
    world = world.with_setup(|configured| {
        configured.form =
            FakeForm::default().with_body(r#"{"access_token":"up-1","expires_in":3600}"#);
    });
    exchange(&world, args)
        .await
        .expect("the envelope is minted");
    let finished = world.bridge.finished_mints();
    assert_eq!(finished[0].scope.as_deref(), Some("read"));
    let calls = world.form.recorded();
    assert_eq!(
        calls[0].form.last(),
        Some(&("scope".to_owned(), "read".to_owned()))
    );
}

#[tokio::test]
async fn the_upstream_scope_is_kept_when_present() {
    let bridge = bridge_callback_server();
    let request = request();
    let mut args = token_args(&request, &bridge);
    args.grant_type = "refresh_token";
    args.refresh_token = Some("sealed-envelope");
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.bridge = FakeBridge::default().with_upstream_scope("read");
    });
    world = world.with_setup(|configured| {
        configured.form =
            FakeForm::default().with_body(r#"{"access_token":"up-1","scope":"openid"}"#);
    });
    exchange(&world, args)
        .await
        .expect("the envelope is minted");
    let finished = world.bridge.finished_mints();
    assert_eq!(finished[0].scope.as_deref(), Some("openid"));
}

#[tokio::test]
async fn a_non_text_scope_does_not_take_the_refresh_scope() {
    let bridge = bridge_callback_server();
    let request = request();
    let mut args = token_args(&request, &bridge);
    args.grant_type = "refresh_token";
    args.refresh_token = Some("sealed-envelope");
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.bridge = FakeBridge::default().with_upstream_scope("read");
    });
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body(r#"{"access_token":"up-1","scope":0}"#);
    });
    exchange(&world, args)
        .await
        .expect("the envelope is minted");
    let finished = world.bridge.finished_mints();
    assert_eq!(finished[0].scope, None);
    let calls = world.form.recorded();
    assert_eq!(
        calls[0].form.last(),
        Some(&("scope".to_owned(), "read".to_owned()))
    );
}

#[tokio::test]
async fn expires_in_keeps_the_json_type_the_upstream_sent() {
    let plain = flow_server("");
    let request = request();
    let mut text_world = World::default();
    text_world = text_world.with_setup(|configured| {
        configured.form =
            FakeForm::default().with_body(r#"{"access_token":"up-1","expires_in":"60"}"#);
    });
    let text = exchange(&text_world, token_args(&request, &plain))
        .await
        .expect("the token is relayed");
    assert_eq!(
        field(&json_body(&text), "expires_in"),
        Json::Text("60".to_owned())
    );
    let mut flag_world = World::default();
    flag_world = flag_world.with_setup(|configured| {
        configured.form =
            FakeForm::default().with_body(r#"{"access_token":"up-1","expires_in":true}"#);
    });
    let flag = exchange(&flag_world, token_args(&request, &plain))
        .await
        .expect("the token is relayed");
    assert_eq!(field(&json_body(&flag), "expires_in"), Json::Bool(true));
    let mut number_world = World::default();
    number_world = number_world.with_setup(|configured| {
        configured.form =
            FakeForm::default().with_body(r#"{"access_token":"up-1","expires_in":3600}"#);
    });
    let number = exchange(&number_world, token_args(&request, &plain))
        .await
        .expect("the token is relayed");
    assert_eq!(field(&json_body(&number), "expires_in"), json("3600"));
    let mut object_world = World::default();
    object_world = object_world.with_setup(|configured| {
        configured.form =
            FakeForm::default().with_body(r#"{"access_token":"up-1","expires_in":{"seconds":5}}"#);
    });
    let object = exchange(&object_world, token_args(&request, &plain))
        .await
        .expect("the token is relayed");
    assert_eq!(field(&json_body(&object), "expires_in"), Json::Null);
}

#[tokio::test]
async fn a_non_object_token_response_skips_binding_and_storage() {
    let plain = flow_server("");
    let request = request();
    let args = token_args(&request, &plain);
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body("[1,2]");
    });
    let reply = exchange(&world, args)
        .await
        .expect("the fault is the reply");
    assert_eq!(reply.status, StatusCode::BAD_GATEWAY);
    assert!(world.binding.calls.entries().is_empty());
    assert!(world.tokens.recorded_stores().is_empty());
}

#[tokio::test]
async fn the_binding_proof_reaches_the_stored_row() {
    let plain = flow_server("");
    let request = request();
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.users.extracted = Some("user-1".to_owned());
    });
    world = world.with_setup(|configured| {
        configured.users.credential_user = Some("user-1".to_owned());
    });
    world = world.with_setup(|configured| {
        configured.binding.proof = Some("proof-1".to_owned());
    });
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body(r#"{"access_token":"up-1"}"#);
    });
    let args = token_args(&request, &plain);
    exchange(&world, args)
        .await
        .expect("the request user stores its own token");
    let stores = world.tokens.recorded_stores();
    assert_eq!(stores.len(), 1);
    assert_eq!(stores[0].proof.as_deref(), Some("proof-1"));
}

#[tokio::test]
async fn a_null_token_type_gets_bearer() {
    let plain = flow_server("");
    let request = request();
    let args = token_args(&request, &plain);
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.form =
            FakeForm::default().with_body(r#"{"access_token":"up-1","token_type":null}"#);
    });
    let reply = exchange(&world, args).await.expect("the token is relayed");
    assert_eq!(
        field(&json_body(&reply), "token_type"),
        Json::Text("Bearer".to_owned())
    );
}
