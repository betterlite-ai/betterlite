use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_a2a::version_convert::JsonObject;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::tls::Verification;
use betterlite_config::types::ProxyTrust;
use betterlite_core::agents::json::AgentJson;
use betterlite_core::agents::{AgentCaller, AgentResponse};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::user_url::error::{SsrfError, UrlParseError, UserUrlError};
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use rstest::rstest;

use crate::agent_endpoints::a2a_forwarding::backend_auth::{
    AgentParams, AppAuth, HopAuth, resolve_backend_auth,
};
use crate::agent_endpoints::a2a_forwarding::error::{BackendAuthError, ForwardingError};
use crate::agent_endpoints::a2a_forwarding::forward::forward_jsonrpc;
use crate::agent_endpoints::a2a_forwarding::headers::{
    CallerIdentity, ForwardingInput, HeaderPairs, caller_identity_headers, forwarding_headers,
};
use crate::agent_endpoints::a2a_forwarding::{
    enforce_inbound_trace_id, jsonrpc_error, validate_push_url,
};

// nothing listens on port 1, so a request to it is refused at once
const CLOSED: &str = "http://127.0.0.1:1/a2a";
const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
const REQUEST: &str = r#"{"jsonrpc":"2.0","id":1,"method":"message/send","params":{}}"#;
const ANSWER: &str = r#"{"jsonrpc":"2.0","id":1,"result":{"kind":"message"}}"#;
const ERROR_ANSWER: &str = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"boom"}}"#;
const APP_HEADER: (&str, &str) = ("Authorization", "Bearer databricks");
const HOP_HEADER: (&str, &str) = ("Authorization", "Bearer hop");

// json! builds objects through serde_json::Map, a type the lint table bans
fn json(text: &str) -> AgentJson {
    serde_json::from_str(text).unwrap()
}

fn object(text: &str) -> JsonObject {
    serde_json::from_str(text).unwrap()
}

fn pairs(items: &[(&str, &str)]) -> HeaderPairs {
    items
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn agent(litellm_params: &str) -> AgentResponse {
    serde_json::from_str(&format!(
        r#"{{"agent_id":"agent-1","agent_name":"helper","agent_card_params":{{"url":"http://agent.test"}},"litellm_params":{litellm_params}}}"#
    ))
    .unwrap()
}

fn client() -> ProxiedClient {
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    ProxiedClient::outbound(&policy).unwrap()
}

fn validator(allowed_hosts: &[&str]) -> UrlValidator<SystemResolver> {
    let hosts: Vec<String> = allowed_hosts
        .iter()
        .map(|host| (*host).to_owned())
        .collect();
    UrlValidator::new(SystemResolver, &hosts, &Verification::Enabled)
}

fn caller_of(user_id: Option<&str>, team_id: Option<&str>) -> AgentCaller {
    AgentCaller {
        user_id: user_id.map(str::to_owned),
        team_id: team_id.map(str::to_owned),
    }
}

#[rstest]
#[case::number_id(
    "7",
    r#"{"jsonrpc":"2.0","id":7,"error":{"code":-32601,"message":"Method not found"}}"#
)]
#[case::text_id(
    r#""req-1""#,
    r#"{"jsonrpc":"2.0","id":"req-1","error":{"code":-32601,"message":"Method not found"}}"#
)]
#[case::null_id(
    "null",
    r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32601,"message":"Method not found"}}"#
)]
fn jsonrpc_error_carries_the_id_code_and_message(#[case] request_id: &str, #[case] expected: &str) {
    let body = jsonrpc_error(&json(request_id), -32_601, "Method not found");
    assert_eq!(serde_json::to_value(&body).unwrap(), json(expected));
}

#[rstest]
#[case::key_only(None, Some("user-key"), Some("team-key"), &[("X-LiteLLM-User-Id", "user-key"), ("X-LiteLLM-Team-Id", "team-key")])]
#[case::agent_caller_wins(Some(caller_of(Some("user-agent"), Some("team-agent"))), Some("user-key"), Some("team-key"), &[("X-LiteLLM-User-Id", "user-agent"), ("X-LiteLLM-Team-Id", "team-agent")])]
#[case::agent_caller_without_user(Some(caller_of(None, Some("team-agent"))), Some("user-key"), Some("team-key"), &[("X-LiteLLM-Team-Id", "team-agent")])]
#[case::agent_caller_without_team(Some(caller_of(Some("user-agent"), None)), Some("user-key"), Some("team-key"), &[("X-LiteLLM-User-Id", "user-agent")])]
#[case::empty_user_dropped(None, Some(""), Some("team-key"), &[("X-LiteLLM-Team-Id", "team-key")])]
#[case::empty_team_dropped(None, Some("user-key"), Some(""), &[("X-LiteLLM-User-Id", "user-key")])]
#[case::empty_agent_values_dropped(Some(caller_of(Some(""), Some(""))), Some("user-key"), Some("team-key"), &[])]
#[case::nothing(None, None, None, &[])]
fn caller_identity_headers_name_the_human_behind_the_call(
    #[case] agent_caller: Option<AgentCaller>,
    #[case] user_id: Option<&str>,
    #[case] team_id: Option<&str>,
    #[case] expected: &[(&str, &str)],
) {
    let caller = CallerIdentity {
        agent_caller,
        user_id: user_id.map(str::to_owned),
        team_id: team_id.map(str::to_owned),
    };
    assert_eq!(caller_identity_headers(&caller), pairs(expected));
}

fn forwarding(
    caller_identity: &[(&str, &str)],
    trace_id: Option<&str>,
    agent_extra_headers: Option<&[(&str, &str)]>,
    backend_auth: Option<&[(&str, &str)]>,
) -> Option<HeaderPairs> {
    forwarding_headers(&ForwardingInput {
        caller_identity: pairs(caller_identity),
        trace_id: trace_id.map(str::to_owned),
        agent_extra_headers: agent_extra_headers.map(pairs),
        backend_auth: backend_auth.map(pairs),
    })
}

#[test]
fn forwarding_headers_drop_reserved_and_minted_names_from_the_agent_headers() {
    let headers = forwarding(
        &[],
        None,
        Some(&[
            ("X-Custom", "kept"),
            ("x-litellm-api-key", "dropped"),
            ("X-LiteLLM-Team-Id", "dropped"),
            ("authorization", "stale"),
        ]),
        Some(&[APP_HEADER]),
    );
    assert_eq!(headers, Some(pairs(&[("X-Custom", "kept"), APP_HEADER])));
}

#[test]
fn forwarding_headers_keep_agent_headers_when_nothing_is_minted() {
    let headers = forwarding(&[], None, Some(&[("authorization", "agent-own")]), None);
    assert_eq!(headers, Some(pairs(&[("authorization", "agent-own")])));
}

#[test]
fn forwarding_headers_put_identity_then_trace_then_backend_auth_after_the_agent_headers() {
    let headers = forwarding(
        &[("X-LiteLLM-User-Id", "user-1")],
        Some("trace-1"),
        Some(&[("X-Custom", "kept")]),
        Some(&[APP_HEADER]),
    );
    let expected = pairs(&[
        ("X-Custom", "kept"),
        ("X-LiteLLM-User-Id", "user-1"),
        ("X-LiteLLM-Trace-Id", "trace-1"),
        APP_HEADER,
    ]);
    assert_eq!(headers, Some(expected));
}

#[test]
fn forwarding_headers_let_a_later_source_win_on_the_exact_name_in_the_first_place() {
    let headers = forwarding(
        &[("X-LiteLLM-User-Id", "user-1")],
        Some("trace-1"),
        None,
        Some(&[
            ("X-LiteLLM-User-Id", "minted"),
            ("x-litellm-trace-id", "other"),
        ]),
    );
    let expected = pairs(&[
        ("X-LiteLLM-User-Id", "minted"),
        ("X-LiteLLM-Trace-Id", "trace-1"),
        ("x-litellm-trace-id", "other"),
    ]);
    assert_eq!(headers, Some(expected));
}

#[test]
fn forwarding_headers_keep_names_that_differ_only_in_case() {
    let headers = forwarding(
        &[],
        None,
        Some(&[("x-trace", "lower"), ("X-Trace", "upper")]),
        None,
    );
    assert_eq!(
        headers,
        Some(pairs(&[("x-trace", "lower"), ("X-Trace", "upper")]))
    );
}

#[rstest]
#[case::absent(None)]
#[case::empty(Some(""))]
fn forwarding_headers_skip_a_missing_trace_id(#[case] trace_id: Option<&str>) {
    let headers = forwarding(&[("X-LiteLLM-User-Id", "user-1")], trace_id, None, None);
    assert_eq!(headers, Some(pairs(&[("X-LiteLLM-User-Id", "user-1")])));
}

#[rstest]
#[case::all_absent(None, None)]
#[case::all_empty(Some(&[][..]), Some(&[][..]))]
#[case::only_reserved_names(Some(&[("X-LiteLLM-Key", "dropped")][..]), None)]
fn forwarding_headers_answer_none_when_nothing_is_left(
    #[case] agent_extra_headers: Option<&[(&str, &str)]>,
    #[case] backend_auth: Option<&[(&str, &str)]>,
) {
    assert_eq!(
        forwarding(&[], Some(""), agent_extra_headers, backend_auth),
        None
    );
}

#[derive(Debug, thiserror::Error)]
#[error("{side} failed")]
struct SideFailure {
    side: &'static str,
}

fn side_answer(
    fails: bool,
    side: &'static str,
    header: (&str, &str),
) -> Result<Option<HeaderPairs>, SideFailure> {
    if fails {
        Err(SideFailure { side })
    } else {
        Ok(Some(pairs(&[header])))
    }
}

struct FakeApp {
    fails: bool,
}

impl AppAuth for FakeApp {
    type Failure = SideFailure;

    fn resolve(
        &self,
        _litellm_params: &AgentParams,
    ) -> impl Future<Output = Result<Option<HeaderPairs>, SideFailure>> + Send {
        ready(side_answer(self.fails, "databricks", APP_HEADER))
    }
}

struct FakeHop {
    fails: bool,
    providers: Mutex<Vec<Option<String>>>,
}

impl HopAuth for FakeHop {
    type Failure = SideFailure;

    fn resolve(
        &self,
        _litellm_params: &AgentParams,
        custom_llm_provider: Option<&str>,
    ) -> impl Future<Output = Result<Option<HeaderPairs>, SideFailure>> + Send {
        self.providers
            .lock()
            .unwrap()
            .push(custom_llm_provider.map(str::to_owned));
        ready(side_answer(self.fails, "hop", HOP_HEADER))
    }
}

fn hop(fails: bool) -> FakeHop {
    FakeHop {
        fails,
        providers: Mutex::new(Vec::new()),
    }
}

fn params(text: &str) -> AgentParams {
    serde_json::from_str(text).unwrap()
}

#[rstest]
#[case::oauth_block(r#"{"databricks_oauth":{"client_id":"id"}}"#, APP_HEADER)]
#[case::block_of_another_type(r#"{"databricks_oauth":true}"#, APP_HEADER)]
#[case::false_block(r#"{"databricks_oauth":false}"#, APP_HEADER)]
#[case::no_block("{}", HOP_HEADER)]
#[case::null_block(r#"{"databricks_oauth":null}"#, HOP_HEADER)]
#[case::empty_block(r#"{"databricks_oauth":{}}"#, APP_HEADER)]
#[tokio::test]
async fn resolve_backend_auth_leaves_only_an_absent_or_null_block_to_hop_auth(
    #[case] litellm_params: &str,
    #[case] expected: (&str, &str),
) {
    let hop_auth = hop(false);
    let header = resolve_backend_auth(
        &FakeApp { fails: false },
        &hop_auth,
        &params(litellm_params),
        Some("a2a"),
    )
    .await
    .unwrap();
    assert_eq!(header, Some(pairs(&[expected])));
}

#[tokio::test]
async fn resolve_backend_auth_hands_the_provider_to_hop_auth() {
    let hop_auth = hop(false);
    let app = FakeApp { fails: false };
    resolve_backend_auth(&app, &hop_auth, &params("{}"), Some("azure_ai"))
        .await
        .unwrap();
    resolve_backend_auth(&app, &hop_auth, &params("{}"), None)
        .await
        .unwrap();
    assert_eq!(
        *hop_auth.providers.lock().unwrap(),
        vec![Some("azure_ai".to_owned()), None]
    );
}

#[tokio::test]
async fn resolve_backend_auth_keeps_the_failing_side() {
    let block = params(r#"{"databricks_oauth":{"client_id":"id"}}"#);
    let databricks =
        resolve_backend_auth(&FakeApp { fails: true }, &hop(false), &block, None).await;
    assert!(matches!(
        databricks,
        Err(BackendAuthError::Databricks { source }) if source.side == "databricks"
    ));
    let hop_failure =
        resolve_backend_auth(&FakeApp { fails: false }, &hop(true), &params("{}"), None).await;
    assert!(matches!(
        hop_failure,
        Err(BackendAuthError::Hop { source }) if source.side == "hop"
    ));
}

#[rstest]
#[case::no_chain_id(None)]
#[case::empty_chain_id(Some(""))]
fn enforce_inbound_trace_id_refuses_a_required_but_missing_trace_id(
    #[case] chain_id: Option<&str>,
) {
    let required = agent(r#"{"require_trace_id_on_calls_to_agent":true}"#);
    let error = enforce_inbound_trace_id(
        &required.agent_id,
        required.litellm_params.as_ref(),
        chain_id,
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Agent 'agent-1' requires x-litellm-trace-id header on all inbound requests."
    );
    assert!(
        matches!(error, ForwardingError::TraceIdRequired { agent_id } if agent_id == "agent-1")
    );
}

#[rstest]
#[case::required_and_given(r#"{"require_trace_id_on_calls_to_agent":true}"#, Some("trace-1"))]
#[case::not_required(r#"{"require_trace_id_on_calls_to_agent":false}"#, None)]
#[case::null_flag(r#"{"require_trace_id_on_calls_to_agent":null}"#, None)]
#[case::no_flag("{}", None)]
#[case::no_params("null", None)]
fn enforce_inbound_trace_id_passes_otherwise(
    #[case] litellm_params: &str,
    #[case] chain_id: Option<&str>,
) {
    let checked = agent(litellm_params);
    enforce_inbound_trace_id(&checked.agent_id, checked.litellm_params.as_ref(), chain_id).unwrap();
}

#[test]
fn enforce_inbound_trace_id_refuses_a_flag_that_is_no_boolean() {
    let flagged = agent(r#"{"require_trace_id_on_calls_to_agent":"yes"}"#);
    let error = enforce_inbound_trace_id(
        &flagged.agent_id,
        flagged.litellm_params.as_ref(),
        Some("trace-1"),
    )
    .unwrap_err();
    assert!(matches!(error, ForwardingError::TraceIdFlag));
}

#[rstest]
#[case::plain_http("http://10.0.0.1/hook")]
#[case::other_scheme("ftp://10.0.0.1/hook")]
#[case::no_scheme("10.0.0.1/hook")]
#[case::empty("")]
#[tokio::test]
async fn validate_push_url_refuses_every_scheme_but_https(#[case] url: &str) {
    let error = validate_push_url(&validator(&["10.0.0.1"]), url)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Push notification URL must use HTTPS");
    assert!(matches!(error, ForwardingError::PushUrlScheme));
}

#[rstest]
#[case::lowercase("https://10.0.0.1/hook")]
#[case::uppercase("HTTPS://10.0.0.1/hook")]
#[tokio::test]
async fn validate_push_url_passes_an_https_url_the_validator_allows(#[case] url: &str) {
    validate_push_url(&validator(&["10.0.0.1"]), url)
        .await
        .unwrap();
}

#[tokio::test]
async fn validate_push_url_hands_the_validator_refusal_back() {
    let error = validate_push_url(&validator(&[]), "https://10.0.0.1/hook")
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("URL targets a blocked address (10.0.0.1).")
    );
    assert!(matches!(
        error,
        ForwardingError::PushUrl(UserUrlError::Ssrf(SsrfError::BlockedAddress { .. }))
    ));
}

#[tokio::test]
async fn validate_push_url_refuses_a_url_it_cannot_parse() {
    let error = validate_push_url(&validator(&[]), "https://[::1/hook")
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ForwardingError::PushUrl(UserUrlError::Parse(UrlParseError::InvalidIpv6Url))
    ));
}

async fn forward_to(status: &str, answer: &str) -> Result<JsonObject, ForwardingError> {
    let upstream = serve(reply(status, &JSON_HEADERS, answer), Duration::ZERO).unwrap();
    let url = format!("http://{}/a2a", upstream.address);
    let result = forward_jsonrpc(&client(), &url, &json(REQUEST), None).await;
    upstream.finish().unwrap();
    result
}

#[tokio::test]
async fn forward_jsonrpc_posts_the_body_with_the_json_and_extra_headers() {
    let upstream = serve(reply("200 OK", &JSON_HEADERS, ANSWER), Duration::ZERO).unwrap();
    let url = format!("http://{}/a2a", upstream.address);
    let extra = pairs(&[("X-Agent-Token", "token-1")]);
    let answer = forward_jsonrpc(&client(), &url, &json(REQUEST), Some(&extra))
        .await
        .unwrap();
    assert_eq!(answer, object(ANSWER));
    let request = upstream.finish().unwrap();
    assert!(request.line.starts_with("POST /a2a "), "{}", request.line);
    let head = request.head.to_lowercase();
    assert!(
        head.contains("\r\ncontent-type: application/json\r\n"),
        "{head}"
    );
    assert!(head.contains("\r\nx-agent-token: token-1\r\n"), "{head}");
    assert_eq!(json(&request.body), json(REQUEST));
}

#[tokio::test]
async fn forward_jsonrpc_lets_an_extra_content_type_replace_the_json_one() {
    let upstream = serve(reply("200 OK", &JSON_HEADERS, ANSWER), Duration::ZERO).unwrap();
    let url = format!("http://{}/a2a", upstream.address);
    let extra = pairs(&[("Content-Type", "application/a2a+json")]);
    forward_jsonrpc(&client(), &url, &json(REQUEST), Some(&extra))
        .await
        .unwrap();
    let head = upstream.finish().unwrap().head.to_lowercase();
    assert_eq!(head.matches("\r\ncontent-type:").count(), 1, "{head}");
    assert!(
        head.contains("\r\ncontent-type: application/a2a+json\r\n"),
        "{head}"
    );
}

#[rstest]
#[case::success("200 OK", ANSWER)]
#[case::error_on_a_failed_status("500 Internal Server Error", ERROR_ANSWER)]
#[case::error_on_a_success("200 OK", ERROR_ANSWER)]
#[tokio::test]
async fn forward_jsonrpc_returns_the_agent_object(#[case] status: &str, #[case] answer: &str) {
    assert_eq!(forward_to(status, answer).await.unwrap(), object(answer));
}

#[rstest]
#[case::object_without_error("502 Bad Gateway", ANSWER, 502)]
#[case::not_json("503 Service Unavailable", "<html>busy</html>", 503)]
#[case::json_list("404 Not Found", "[1, 2]", 404)]
#[tokio::test]
async fn forward_jsonrpc_fails_on_a_failed_status_without_an_error_object(
    #[case] status: &str,
    #[case] answer: &str,
    #[case] expected: u16,
) {
    let error = forward_to(status, answer).await.unwrap_err();
    assert!(matches!(error, ForwardingError::Status { status: answered } if answered == expected));
}

#[rstest]
#[case::not_json("<html>ok</html>")]
#[case::json_list("[1, 2]")]
#[case::json_text(r#""done""#)]
#[tokio::test]
async fn forward_jsonrpc_fails_on_a_success_that_is_no_object(#[case] answer: &str) {
    let error = forward_to("200 OK", answer).await.unwrap_err();
    assert!(matches!(error, ForwardingError::Body(_)));
}

#[tokio::test]
async fn forward_jsonrpc_fails_when_the_agent_cannot_be_reached() {
    let error = forward_jsonrpc(&client(), CLOSED, &json(REQUEST), None)
        .await
        .unwrap_err();
    assert!(matches!(error, ForwardingError::Send(_)));
}

#[tokio::test]
async fn forward_jsonrpc_refuses_a_url_or_header_it_cannot_send() {
    let bad_url = forward_jsonrpc(&client(), "not a url", &json(REQUEST), None).await;
    assert!(matches!(bad_url, Err(ForwardingError::AgentUrl(_))));
    let bad_name = pairs(&[("bad name", "value")]);
    let named = forward_jsonrpc(&client(), CLOSED, &json(REQUEST), Some(&bad_name)).await;
    assert!(matches!(named, Err(ForwardingError::HeaderName { name, .. }) if name == "bad name"));
    let bad_value = pairs(&[("X-Line", "one\ntwo")]);
    let valued = forward_jsonrpc(&client(), CLOSED, &json(REQUEST), Some(&bad_value)).await;
    assert!(matches!(valued, Err(ForwardingError::HeaderValue { name, .. }) if name == "X-Line"));
}
