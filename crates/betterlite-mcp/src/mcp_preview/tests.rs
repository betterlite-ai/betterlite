#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future as _, pending, poll_fn, ready};
use std::io;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_db::mcp_stored_contracts::{MCPAuth, MCPTransport, MCPUpstreamProtocol};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use uuid::Uuid;

use super::prepare::{PreparedPreview, prepare_client};
use super::timeouts::Timeouts;
use super::{
    Cancelled, Outcome, PreviewRequest, STAGED_AUTH_VALUE_AUTH_TYPES, execute_with_mcp_client,
};
use crate::client::cleanup::failure::{ErrorContext, Failure};
use crate::client::sessions::error::McpFailure;
use crate::credentials::{AuthValue, Request};
use crate::outbound_credentials::adapter::{to_server_spec, to_subject};
use crate::server_payload::request::NewMCPServerRequest;
use crate::server_record::OAuth2Flow;

fn request(input: &str) -> PreviewRequest {
    PreviewRequest {
        server: serde_json::from_str::<NewMCPServerRequest>(input).unwrap(),
        mcp_auth_header: None,
        oauth2_headers: BTreeMap::new(),
        raw_headers: BTreeMap::new(),
    }
}

const TIMEOUTS: Timeouts = Timeouts {
    client: Duration::from_secs(60),
    listing: Duration::from_secs(30),
};

#[test]
fn staged_auth_values_are_exported() {
    assert_eq!(
        STAGED_AUTH_VALUE_AUTH_TYPES,
        ["api_key", "bearer_token", "basic", "authorization", "token"]
    );
}

#[rstest]
#[case::absent(None, "")]
#[case::none(Some(MCPAuth::None), "")]
#[case::key(Some(MCPAuth::ApiKey), "")]
#[case::bearer(Some(MCPAuth::BearerToken), "")]
#[case::basic(Some(MCPAuth::Basic), "")]
#[case::authorization(Some(MCPAuth::Authorization), "")]
#[case::token(Some(MCPAuth::Token), "")]
#[case::oauth(Some(MCPAuth::Oauth2), "saved")]
#[case::aws(Some(MCPAuth::AwsSigv4), "saved")]
#[case::exchange(Some(MCPAuth::Oauth2TokenExchange), "saved")]
#[case::jag(Some(MCPAuth::Oauth2IdJag), "saved")]
#[case::passthrough(Some(MCPAuth::TruePassthrough), "saved")]
#[case::delegate(Some(MCPAuth::OauthDelegate), "saved")]
fn preview_ids(#[case] auth: Option<MCPAuth>, #[case] expected: &str) {
    let mut input = request(r#"{"server_id":"saved"}"#);
    input.server.auth_type = auth;
    let prepared = prepare_client(input).unwrap();
    assert_eq!(prepared.server.fields.server_id, expected);
}

#[rstest]
#[case::missing("{}")]
#[case::null(r#"{"credentials":null}"#)]
#[case::empty(r#"{"credentials":{}}"#)]
#[case::null_fields(r#"{"credentials":{"client_id":null,"client_secret":null,"scopes":null}}"#)]
fn credentials_default_to_absent(#[case] source: &str) {
    let prepared = prepare_client(request(source)).unwrap();
    assert!(prepared.server.fields.client_id.is_none());
    assert!(prepared.server.fields.client_secret.is_none());
    assert!(prepared.server.fields.scopes.is_none());
}

#[rstest]
#[case::inferred(
    None,
    Some("https://issuer/token"),
    Some(OAuth2Flow::ClientCredentials),
    false
)]
#[case::explicit(
    Some(OAuth2Flow::ClientCredentials),
    Some("https://issuer/token"),
    Some(OAuth2Flow::ClientCredentials),
    false
)]
#[case::no_endpoint(Some(OAuth2Flow::ClientCredentials), None, None, true)]
#[case::interactive(
    Some(OAuth2Flow::AuthorizationCode),
    Some("https://issuer/token"),
    Some(OAuth2Flow::AuthorizationCode),
    true
)]
fn oauth_flow_and_headers(
    #[case] flow: Option<OAuth2Flow>,
    #[case] endpoint: Option<&str>,
    #[case] expected: Option<OAuth2Flow>,
    #[case] forwarded: bool,
) {
    let mut input =
        request(r#"{"credentials":{"client_id":"id","client_secret":"secret","scopes":["read"]}}"#);
    input.server.oauth2_flow = flow;
    input.server.token_url = endpoint.map(str::to_owned);
    input
        .oauth2_headers
        .insert("Authorization".to_owned(), SecretString::from("caller"));
    let prepared = prepare_client(input).unwrap();
    assert_eq!(prepared.server.fields.oauth2_flow, expected);
    assert_eq!(prepared.server.fields.client_id.as_deref(), Some("id"));
    assert_eq!(
        prepared
            .server
            .fields
            .client_secret
            .as_ref()
            .unwrap()
            .0
            .0
            .expose_secret(),
        "secret"
    );
    assert_eq!(prepared.server.fields.scopes, Some(vec!["read".to_owned()]));
    assert_eq!(
        prepared.extra_headers.contains_key("Authorization"),
        forwarded
    );
}

#[rstest]
#[case::bearer("Bearer fresh", "fresh")]
#[case::case_insensitive("bEaReR fresh", "fresh")]
#[case::bare("fresh", "fresh")]
#[case::other_scheme("Token longtoken", "Token longtoken")]
#[case::unicode("Bearer é", "é")]
#[case::empty("", "")]
#[tokio::test]
async fn presented_token_is_request_local(#[case] authorization: &str, #[case] token: &str) {
    let mut input = request(
        r#"{"auth_type":"oauth2","server_id":"saved","url":"https://mcp.test","oauth2_flow":"authorization_code"}"#,
    );
    input.oauth2_headers.insert(
        "Authorization".to_owned(),
        SecretString::from(authorization),
    );
    input
        .oauth2_headers
        .insert("X-Caller".to_owned(), SecretString::from("discard"));
    let prepared = prepare_client(input).unwrap();
    assert!(prepared.extra_headers.is_empty());
    let provider = prepared.cred_provider.unwrap();
    let stored = provider
        .collaborators
        .oauth_token_store
        .fetch("", "saved")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.access_token.expose_secret(), token);
    assert!(stored.expires_at.is_none());
    assert!(stored.scopes.is_empty());
    let spec = to_server_spec(&prepared.server).unwrap().unwrap();
    let auth = provider
        .resolve_credentials(&to_subject(None, None), &spec)
        .await
        .unwrap();
    let outgoing = auth
        .authenticate(Request {
            method: "POST".to_owned(),
            url: "https://mcp.test".to_owned(),
            headers: BTreeMap::new(),
        })
        .unwrap();
    assert_eq!(
        outgoing.headers.get("Authorization"),
        Some(&format!("Bearer {token}"))
    );
}

#[rstest]
#[case::defaults(&[], 60, 30)]
#[case::environment(&[("LITELLM_MCP_CLIENT_TIMEOUT", "12"), ("LITELLM_MCP_TOOL_LISTING_TIMEOUT", "7")], 12, 7)]
fn timeout_defaults(#[case] vars: &[(&str, &str)], #[case] client: u64, #[case] listing: u64) {
    let lookup = vars
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    let config = ConfigLoader { lookup }.load("").unwrap();
    let resolved = Timeouts::try_from(&config.sections.mcp_tool_helpers).unwrap();
    assert_eq!(resolved.client, Duration::from_secs(client));
    assert_eq!(resolved.listing, Duration::from_secs(listing));
}

#[tokio::test]
async fn returns_operation_value() {
    let result = execute_with_mcp_client(
        request("{}"),
        TIMEOUTS,
        Uuid::nil(),
        |_prepared| ready(Ok::<_, Failure<io::Error>>(41_u32)),
        |client| ready(Ok(client.checked_add(1).unwrap())),
    )
    .await
    .unwrap();
    assert_eq!(result, Outcome::Success(42_u32));
}

#[rstest]
#[case::discovery(31, 0)]
#[case::operation(0, 31)]
#[case::combined(20, 20)]
#[tokio::test(start_paused = true)]
async fn whole_preview_deadline(#[case] discovery: u64, #[case] operation: u64) {
    let result = execute_with_mcp_client(
        request("{}"),
        TIMEOUTS,
        Uuid::nil(),
        |_prepared| async move {
            tokio::time::sleep(Duration::from_secs(discovery)).await;
            Ok::<_, Failure<io::Error>>(())
        },
        |()| async move {
            tokio::time::sleep(Duration::from_secs(operation)).await;
            Ok(())
        },
    )
    .await
    .unwrap();
    let Outcome::Error(error) = result else {
        panic!("expected a deadline error")
    };
    assert!(error.message.contains("30s"));
    assert_eq!(
        serde_json::to_string(&error).unwrap(),
        format!(
            r#"{{"status":"error","error":true,"message":{}}}"#,
            serde_json::to_string(&error.message).unwrap()
        )
    );
}

#[tokio::test]
async fn cancellation_is_not_an_error_response() {
    let stopped = execute_with_mcp_client(
        request("{}"),
        TIMEOUTS,
        Uuid::nil(),
        |_prepared| {
            ready(Err::<(), _>(Failure::<io::Error>::Group(vec![
                Failure::Cancelled,
            ])))
        },
        |()| ready(Ok(())),
    )
    .await;
    assert!(stopped.is_err());
}

#[tokio::test]
#[should_panic(expected = "operation panic")]
async fn panics_are_not_caught() {
    let _result: Result<Outcome<()>, Cancelled> = execute_with_mcp_client(
        request("{}"),
        TIMEOUTS,
        Uuid::nil(),
        |_prepared| ready(Ok::<_, Failure<io::Error>>(())),
        |()| async {
            panic!("operation panic");
        },
    )
    .await;
}

#[tokio::test]
async fn dropping_runner_drops_creation() {
    let held = Arc::new(());
    let captured = Arc::clone(&held);
    let mut running = Box::pin(execute_with_mcp_client(
        request("{}"),
        TIMEOUTS,
        Uuid::nil(),
        |_prepared| async move {
            let _owned = captured;
            pending::<Result<(), Failure<io::Error>>>().await
        },
        |()| ready(Ok(())),
    ));
    poll_fn(|context| {
        assert!(running.as_mut().poll(context).is_pending());
        Poll::Ready(())
    })
    .await;
    drop(running);
    assert_eq!(Arc::strong_count(&held), 1);
}

#[rstest]
#[case::short(Some(4.0), 30, "within 4s")]
#[case::long(Some(90.0), 30, "within 30s")]
#[case::fallback(None, 90, "within 60s")]
#[case::zero(Some(0.0), 30, "within 0s")]
#[tokio::test]
async fn protocol_timeout_defaults(
    #[case] client: Option<f64>,
    #[case] listing: u64,
    #[case] expected: &str,
) {
    let mut input = request("{}");
    input.server.timeout = client;
    let limits = Timeouts {
        client: TIMEOUTS.client,
        listing: Duration::from_secs(listing),
    };
    let failure = McpFailure {
        code: -32001,
        message: "secret".to_owned(),
        context: Some(ErrorContext::Timeout),
    };
    let result = execute_with_mcp_client(
        input,
        limits,
        Uuid::nil(),
        |_prepared| ready(Ok(())),
        |()| ready(Err::<(), _>(Failure::Error(Arc::new(failure)))),
    )
    .await
    .unwrap();
    let Outcome::Error(error) = result else {
        panic!("expected a protocol timeout")
    };
    assert!(error.message.contains(expected));
}

fn prepared_fixture() -> PreparedPreview {
    let mut input = request(
        r#"{"alias":"edited","server_name":"fallback","url":"https://edited.test","transport":"http","timeout":9,"command":"npx","args":["test"],"env":{"A":"value"},"static_headers":{"X-Test":"static"},"issuer":"https://issuer","token_url":"https://issuer/token","authorization_url":"https://issuer/auth","registration_url":"https://issuer/register","instructions":"hello","mcp_info":{"protocol_version":"2025-03-26"}}"#,
    );
    input
        .oauth2_headers
        .insert("X-Test".to_owned(), SecretString::from("caller"));
    input
        .raw_headers
        .insert("X-Env".to_owned(), SecretString::from("safe"));
    input.mcp_auth_header = Some(AuthValue::Text(SecretString::from("key")));
    prepare_client(input).unwrap()
}

#[test]
fn prepared_fields_and_header_priority() {
    let prepared = prepared_fixture();
    let fields = &prepared.server.fields;
    assert_eq!(fields.name, "edited");
    assert_eq!(fields.url.as_deref(), Some("https://edited.test"));
    assert_eq!(fields.transport, MCPTransport::Http);
    assert_eq!(fields.protocol_version, Some(MCPUpstreamProtocol::Mar2025));
    assert_eq!(fields.timeout.unwrap().to_string(), "9");
    assert_eq!(fields.command.as_deref(), Some("npx"));
    assert_eq!(fields.args, Some(vec!["test".to_owned()]));
    assert_eq!(fields.env.as_ref().unwrap().get("A").unwrap(), "value");
    assert_eq!(fields.issuer.as_deref(), Some("https://issuer"));
    assert_eq!(
        fields.authorization_url.as_deref(),
        Some("https://issuer/auth")
    );
    assert_eq!(
        fields.registration_url.as_deref(),
        Some("https://issuer/register")
    );
    assert_eq!(fields.instructions.as_deref(), Some("hello"));
    assert_eq!(
        prepared
            .extra_headers
            .get("X-Test")
            .unwrap()
            .expose_secret(),
        "static"
    );
    assert_eq!(
        prepared.raw_headers.get("X-Env").unwrap().expose_secret(),
        "safe"
    );
    let Some(AuthValue::Text(key)) = prepared.mcp_auth_header else {
        panic!("missing staged key")
    };
    assert_eq!(key.expose_secret(), "key");
}

#[rstest]
#[case::no_id(r#"{"client_secret":"secret"}"#)]
#[case::no_secret(r#"{"client_id":"id"}"#)]
#[case::neither("{}")]
fn partial_credentials_keep_headers(#[case] credentials: &str) {
    let input = request(&format!(
        r#"{{"credentials":{credentials},"token_url":"https://issuer/token"}}"#
    ));
    let prepared = prepare_client(input).unwrap();
    assert_eq!(prepared.server.fields.oauth2_flow, None);
}

#[tokio::test(start_paused = true)]
async fn accepts_operation_before_deadline() {
    let result = execute_with_mcp_client(
        request("{}"),
        TIMEOUTS,
        Uuid::nil(),
        |_prepared| ready(Ok::<_, Failure<io::Error>>(())),
        |()| async {
            tokio::time::sleep(Duration::from_secs(29)).await;
            Ok(())
        },
    )
    .await
    .unwrap();
    assert_eq!(result, Outcome::Success(()));
}

#[rstest]
#[case::client("litellm_settings:\n  mcp_client_timeout: '-1'")]
#[case::listing("litellm_settings:\n  mcp_tool_listing_timeout: '-1'")]
fn invalid_timeout_defaults_are_errors(#[case] source: &str) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    assert!(Timeouts::try_from(&config.sections.mcp_tool_helpers).is_err());
}

#[rstest]
#[case::server(r#"{"server_name":"fallback"}"#, "fallback")]
#[case::empty_alias(r#"{"alias":"","server_name":"fallback"}"#, "")]
#[case::missing("{}", "")]
fn preview_name_defaults(#[case] source: &str, #[case] expected: &str) {
    let prepared = prepare_client(request(source)).unwrap();
    assert_eq!(prepared.server.fields.name, expected);
    assert!(prepared.cred_provider.is_none());
}
