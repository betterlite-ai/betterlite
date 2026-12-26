#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::params::ParameterError;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;

use super::support;
use crate::openai_dispatch::OpenAi;
use crate::openai_dispatch::fixtures::answer::RecordedRequest;
use crate::operation::{ChatOperation, OperationError, OperationRequest};
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;
use crate::provider::Adapter as _;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;

const MODEL: &str = "gpt-4";
const MESSAGES: &str = r#"[{"role":"user","content":"hi"}]"#;

fn deployment() -> Deployment {
    let mut params = IndexMap::new();
    params.insert(String::from("model"), support::text_value(MODEL));
    params.insert(
        String::from("api_base"),
        support::text_value("http://127.0.0.1:9/v1"),
    );
    params.insert(
        String::from("api_key"),
        support::text_value("deployment-key"),
    );
    Deployment::from_params(params).expect("the deployment")
}

fn runtime(experimental: bool) -> Arc<RegionalRuntime> {
    let proxy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("a policy");
    let client = ProxiedClient::outbound(&Arc::new(proxy)).expect("a client");
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("model_list: []\n")
    .expect("a config");
    let mut runtime = RegionalRuntime::new(
        &config,
        &client,
        Arc::new(ModelCatalog::default()),
        Arc::new(config.sections.user_url_policy.clone()),
        LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::default(),
        },
    )
    .expect("runtime");
    runtime.hosted.experimental_handler = experimental;
    Arc::new(runtime)
}

fn prepare_with(given: &Deployment, body: &str) -> Result<PreparedRequest, OperationError> {
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from(MODEL),
        request: support::chat_request(body),
        control: ControlOptions::default(),
    }));
    OpenAi.prepare(&operation, given, &support::composition().catalog)
}

fn build_with(given: &Deployment, body: &str) -> PreparedRequest {
    prepare_with(given, body).expect("the chat prepares")
}

fn build(body: &str) -> PreparedRequest {
    build_with(&deployment(), body)
}

fn prepared(body: &str) -> RecordedRequest {
    RecordedRequest::of(&build(body)).expect("a prepared chat request")
}

#[test]
fn chat_request_sends_the_extra_headers() {
    let body = format!(
        r#"{{"model":"{MODEL}","messages":{MESSAGES},"extra_headers":{{"x-caller":"one","Authorization":"Bearer caller-key"}}}}"#
    );
    let sent = prepared(&body);
    assert_eq!(sent.header("x-caller"), Some("one"));
    assert_eq!(
        sent.header("authorization"),
        Some("Bearer caller-key"),
        "a caller Authorization replaces the deployment bearer"
    );
    assert_eq!(sent.header("accept"), Some("application/json"));
    let fields = support::body_fields(&sent.body);
    assert!(
        fields.get("extra_headers").is_none(),
        "extra_headers never reaches the body"
    );
}

#[test]
fn body_headers_key_goes_upstream_as_headers() {
    let body = format!(
        r#"{{"model":"{MODEL}","messages":{MESSAGES},"headers":{{"x-body":"body","x-shared":"from-headers"}},"extra_headers":{{"x-shared":"from-extra","x-extra":"extra"}}}}"#
    );
    let sent = prepared(&body);
    assert_eq!(sent.header("x-body"), Some("body"));
    assert_eq!(sent.header("x-shared"), Some("from-extra"));
    assert_eq!(sent.header("x-extra"), Some("extra"));
    let fields = support::body_fields(&sent.body);
    assert!(
        fields.get("headers").is_none(),
        "the headers map never reaches the body"
    );
    assert!(fields.get("extra_headers").is_none());
}

#[rstest]
#[case::sdk(false)]
#[case::base_handler(true)]
fn url_credentials_override_the_callers_authorization(#[case] experimental: bool) {
    let body = format!(
        r#"{{"model":"{MODEL}","messages":{MESSAGES},"extra_headers":{{"Authorization":"Bearer caller-key"}}}}"#
    );
    let mut given = deployment();
    given.authorization = Some(SecretString::from("Basic dXNlcjpwYXNz"));
    given.regional = Some(runtime(experimental));
    let sent = RecordedRequest::of(&build_with(&given, &body)).expect("a prepared chat");
    assert_eq!(
        sent.header("authorization"),
        Some("Basic dXNlcjpwYXNz"),
        "URL userinfo wins over the caller in experimental={experimental}"
    );
}

fn content_type_values(prepared: &PreparedRequest) -> Vec<&str> {
    let PreparedRequest::Chat(chat) = prepared else {
        panic!("a buffered chat request");
    };
    chat.http
        .headers
        .get_all("content-type")
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect()
}

#[test]
fn caller_headers_override_the_sdk_default_and_the_base_handler_key_wins() {
    let body = format!(
        r#"{{"model":"{MODEL}","messages":{MESSAGES},"extra_headers":{{"Authorization":"Bearer caller-key","content-type":"text/plain"}}}}"#
    );
    let sdk = prepared(&body);
    assert_eq!(sdk.header("authorization"), Some("Bearer caller-key"));
    assert_eq!(
        content_type_values(&build(&body)),
        ["application/json", "text/plain"]
    );
    let mut given = deployment();
    given.regional = Some(runtime(true));
    let base = RecordedRequest::of(&build_with(&given, &body)).expect("a prepared chat");
    assert_eq!(base.header("authorization"), Some("Bearer deployment-key"));
    assert_eq!(
        content_type_values(&build_with(&given, &body)),
        ["text/plain"]
    );
    let canonical = format!(
        r#"{{"model":"{MODEL}","messages":{MESSAGES},"extra_headers":{{"Authorization":"Bearer caller-key","Content-Type":"text/plain"}}}}"#
    );
    assert_eq!(content_type_values(&build(&canonical)), ["text/plain"]);
    assert_eq!(
        content_type_values(&build_with(&given, &canonical)),
        ["text/plain"]
    );
}

#[test]
fn differently_cased_caller_names_both_reach_the_wire() {
    let body = format!(
        r#"{{"model":"{MODEL}","messages":{MESSAGES},"headers":{{"x-trace":"body"}},"extra_headers":{{"X-Trace":"extra"}}}}"#
    );
    let PreparedRequest::Chat(chat) = build(&body) else {
        panic!("a buffered chat request");
    };
    let values: Vec<&str> = chat
        .http
        .headers
        .get_all("x-trace")
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(values, vec!["body", "extra"]);
    let opposite = format!(
        r#"{{"model":"{MODEL}","messages":{MESSAGES},"headers":{{"X-Trace":"body"}},"extra_headers":{{"x-trace":"extra"}}}}"#
    );
    let PreparedRequest::Chat(reversed) = build(&opposite) else {
        panic!("a buffered chat request");
    };
    let reversed_values: Vec<&str> = reversed
        .http
        .headers
        .get_all("x-trace")
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(reversed_values, vec!["body", "extra"]);
}

#[test]
fn exact_replacements_keep_their_position_before_new_differently_cased_names() {
    let body = format!(
        r#"{{"model":"{MODEL}","messages":{MESSAGES},"headers":{{"x-trace":"old","X-Trace":"extra"}},"extra_headers":{{"x-trace":"replacement"}}}}"#
    );
    let PreparedRequest::Chat(chat) = build(&body) else {
        panic!("a buffered chat request");
    };
    let values: Vec<&str> = chat
        .http
        .headers
        .get_all("x-trace")
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(values, vec!["replacement", "extra"]);
}

#[test]
fn experimental_chat_uses_a_caller_authorization_without_a_deployment_key() {
    let body = format!(
        r#"{{"model":"{MODEL}","messages":{MESSAGES},"extra_headers":{{"Authorization":"Bearer caller-key"}}}}"#
    );
    let mut given = deployment();
    given.api_key = None;
    given.regional = Some(runtime(true));
    let sent = RecordedRequest::of(&build_with(&given, &body)).expect("a prepared chat");
    assert_eq!(sent.header("authorization"), Some("Bearer caller-key"));
    let alternate = format!(
        r#"{{"model":"{MODEL}","messages":{MESSAGES},"headers":{{"x-api-key":"alternate"}}}}"#
    );
    let keyed = RecordedRequest::of(&build_with(&given, &alternate)).unwrap();
    assert_eq!(keyed.header("x-api-key"), Some("alternate"));
    assert_eq!(keyed.header("authorization"), None);
    let anonymous = format!(r#"{{"model":"{MODEL}","messages":{MESSAGES}}}"#);
    let unkeyed = RecordedRequest::of(&build_with(&given, &anonymous)).unwrap();
    assert_eq!(unkeyed.header("authorization"), None);
}

#[rstest]
#[case::sdk(false, ["Bearer deployment-key","Bearer caller-key"])]
#[case::base(true, ["Bearer caller-key","Bearer deployment-key"])]
fn experimental_keeps_lowercase_caller_authorization_beside_the_deployment_key(
    #[case] experimental: bool,
    #[case] expected: [&str; 2],
) {
    let body = format!(
        r#"{{"model":"{MODEL}","messages":{MESSAGES},"extra_headers":{{"authorization":"Bearer caller-key"}}}}"#
    );
    let mut given = deployment();
    given.regional = Some(runtime(experimental));
    let PreparedRequest::Chat(chat) = build_with(&given, &body) else {
        panic!("a buffered chat request");
    };
    let values: Vec<&str> = chat
        .http
        .headers
        .get_all("authorization")
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(values, expected);
    let printed = format!("{chat:?}");
    assert!(!printed.contains("caller-key"), "{printed}");
    assert!(!printed.contains("deployment-key"), "{printed}");
}

fn assert_credential_sentinels_are_sensitive(prepared: &PreparedRequest) {
    let PreparedRequest::Chat(chat) = prepared else {
        panic!("a buffered chat request");
    };
    let databricks = chat.http.headers.get("x-databricks-token").unwrap();
    assert_eq!(databricks, "databricks-sentinel");
    assert!(databricks.is_sensitive());
    let mcp = chat.http.headers.get("x-mcp-auth").unwrap();
    assert_eq!(mcp, "mcp-sentinel");
    assert!(mcp.is_sensitive());
    assert_eq!(
        chat.http
            .headers
            .get_all("authorization")
            .iter()
            .next_back()
            .unwrap(),
        "Bearer auth-sentinel"
    );
    assert_eq!(
        chat.http.headers.get("proxy-authorization").unwrap(),
        "Basic proxy-sentinel"
    );
    assert_eq!(
        chat.http.headers.get("x-api-key").unwrap(),
        "x-key-sentinel"
    );
    assert_eq!(
        chat.http.headers.get("api-key").unwrap(),
        "api-key-sentinel"
    );
}

#[test]
fn prepared_requests_redact_every_credential_header_but_send_it() {
    let body = format!(
        r#"{{"model":"{MODEL}","messages":{MESSAGES},"extra_headers":{{"authorization":"Bearer auth-sentinel","proxy-authorization":"Basic proxy-sentinel","x-api-key":"x-key-sentinel","api-key":"api-key-sentinel","x-databricks-token":"databricks-sentinel","x-mcp-auth":"mcp-sentinel"}}}}"#
    );
    let built = build(&body);
    let printed = format!("{built:?}");
    assert!(
        [
            "auth-sentinel",
            "proxy-sentinel",
            "x-key-sentinel",
            "api-key-sentinel",
            "databricks-sentinel",
            "mcp-sentinel",
        ]
        .into_iter()
        .all(|sentinel| !printed.contains(sentinel)),
        "{printed}"
    );
    assert_credential_sentinels_are_sensitive(&built);
}

#[test]
fn an_oversized_header_map_is_refused_at_the_request_boundary() {
    let entries = (0..1025_usize)
        .map(|index| format!(r#""h{index}":"v""#))
        .collect::<Vec<_>>()
        .join(",");
    let body = format!(r#"{{"model":"{MODEL}","messages":{MESSAGES},"headers":{{{entries}}}}}"#);
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from(MODEL),
        request: serde_json::from_str(&body).expect("a raw request"),
        control: ControlOptions::default(),
    }));
    let error = OpenAi
        .prepare(&operation, &deployment(), &support::composition().catalog)
        .expect_err("the oversized map is refused");
    assert!(matches!(
        error,
        OperationError::Parameters {
            source: ParameterError::Encode { .. }
        }
    ));
}
