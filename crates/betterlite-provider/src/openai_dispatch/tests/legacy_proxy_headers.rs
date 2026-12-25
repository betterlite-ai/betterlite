#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;

use super::support;
use crate::legacy_dispatch::Legacy;
use crate::operation::{ChatOperation, EmbeddingOperation, OperationError, OperationRequest};
use crate::prepared::deployment::Deployment;
use crate::provider::Provider;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;

fn client() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("policy");
    ProxiedClient::outbound(&Arc::new(policy)).expect("client")
}

fn runtime() -> Arc<RegionalRuntime> {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("model_list: []\n")
    .expect("config");
    let mut runtime = RegionalRuntime::new(
        &config,
        &client(),
        Arc::new(ModelCatalog::default()),
        Arc::new(config.sections.user_url_policy.clone()),
        LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::default(),
        },
    )
    .expect("runtime");
    runtime.hosted.experimental_handler = true;
    Arc::new(runtime)
}

fn deployment(base: &str, experimental: bool, authorization: Option<&str>) -> Deployment {
    let params = IndexMap::from([
        (String::from("model"), support::text_value("gpt-4o")),
        (String::from("api_base"), support::text_value(base)),
        (String::from("api_key"), support::text_value("proxy-key")),
        (String::from("organization"), support::text_value("org-1")),
    ]);
    let mut entry = Deployment::from_params(params).expect("deployment");
    entry.authorization = authorization.map(SecretString::from);
    if experimental {
        entry.regional = Some(runtime());
    }
    entry
}

fn header_value(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name)
            .then(|| value.trim().to_owned())
    })
}

fn header_values<'head>(head: &'head str, name: &str) -> Vec<&'head str> {
    head.lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| value.trim())
        })
        .collect()
}

async fn send(given: &Deployment, body: &str, serving: Serving) -> Request {
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from("gpt-4o"),
        request: support::chat_request(body),
        control: ControlOptions::default(),
    }));
    let provider = Provider::Legacy(Legacy::LitellmProxy);
    let prepared = provider
        .prepare(&operation, given, &support::composition().catalog)
        .expect("the proxy prepares");
    let _upstream = provider
        .execute(&client(), &prepared, given)
        .await
        .expect("the proxy answers");
    serving.finish().expect("the recorded request")
}

fn fixture() -> (Serving, String) {
    let serving = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            support::CHAT_REPLY,
        ),
        Duration::ZERO,
    )
    .expect("a fixture server");
    let base = format!("http://{}/v1", serving.address);
    (serving, base)
}

#[rstest]
#[case::sdk(false)]
#[case::base_handler(true)]
#[tokio::test]
async fn proxy_url_credentials_override_the_callers_authorization(#[case] experimental: bool) {
    let body = r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}],"extra_headers":{"Authorization":"Bearer caller","x-trace":"one"}}"#;
    let (serving, base) = fixture();
    let given = deployment(&base, experimental, Some("Basic dXNlcjpwYXNz"));
    let request = send(&given, body, serving).await;
    assert_eq!(
        header_value(&request.head, "authorization").as_deref(),
        Some("Basic dXNlcjpwYXNz"),
        "experimental={experimental}"
    );
    assert_eq!(
        header_value(&request.head, "x-trace").as_deref(),
        Some("one")
    );
}

#[tokio::test]
async fn proxy_base_handler_key_wins_and_omits_organization() {
    let body = r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}],"extra_headers":{"Authorization":"Bearer caller","content-type":"text/plain","x-body":"two"}}"#;
    let (serving, base) = fixture();
    let given = deployment(&base, true, None);
    let request = send(&given, body, serving).await;
    assert_eq!(
        header_value(&request.head, "authorization").as_deref(),
        Some("Bearer proxy-key")
    );
    assert_eq!(
        header_value(&request.head, "content-type").as_deref(),
        Some("text/plain")
    );
    assert_eq!(
        header_value(&request.head, "x-body").as_deref(),
        Some("two")
    );
    assert_eq!(header_value(&request.head, "openai-organization"), None);
}

#[tokio::test]
async fn proxy_preserves_the_order_of_differently_cased_caller_headers() {
    let body = r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}],"headers":{"x-trace":"first"},"extra_headers":{"X-Trace":"second"}}"#;
    let (serving, base) = fixture();
    let given = deployment(&base, false, None);
    let request = send(&given, body, serving).await;
    let head = request.head.to_ascii_lowercase();
    let traces: Vec<_> = head
        .lines()
        .filter_map(|line| line.strip_prefix("x-trace: "))
        .collect();
    assert_eq!(traces, ["first", "second"]);
}

#[tokio::test]
async fn proxy_sdk_applies_caller_organization_over_the_configured_default() {
    let body = r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}],"extra_headers":{"OpenAI-Organization":"org-caller"}}"#;
    let (serving, base) = fixture();
    let given = deployment(&base, false, None);
    let request = send(&given, body, serving).await;
    assert_eq!(
        header_value(&request.head, "openai-organization").as_deref(),
        Some("org-caller")
    );
    assert!(!request.head.contains("org-1"));
}

#[tokio::test]
async fn proxy_base_handler_accepts_caller_authorization_without_a_key() {
    let body = r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}],"extra_headers":{"Authorization":"Bearer caller"}}"#;
    let (serving, base) = fixture();
    let mut given = deployment(&base, true, None);
    given.api_key = None;
    let request = send(&given, body, serving).await;
    assert_eq!(
        header_value(&request.head, "authorization").as_deref(),
        Some("Bearer caller")
    );
}

#[rstest]
#[case::sdk(false, ["Bearer proxy-key", "Bearer caller"])]
#[case::base(true, ["Bearer caller", "Bearer proxy-key"])]
#[tokio::test]
async fn proxy_base_handler_keeps_lowercase_caller_authorization_beside_the_key(
    #[case] experimental: bool,
    #[case] expected: [&str; 2],
) {
    let body = r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}],"extra_headers":{"authorization":"Bearer caller"}}"#;
    let (serving, base) = fixture();
    let given = deployment(&base, experimental, None);
    let request = send(&given, body, serving).await;
    let values: Vec<_> = request
        .head
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case("authorization")
                .then(|| value.trim())
        })
        .collect();
    assert_eq!(values, expected);
}

#[tokio::test]
async fn proxy_sdk_mode_keeps_the_callers_authorization_and_organization() {
    let body = r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}],"headers":{"x-body":"body"},"extra_headers":{"Authorization":"Bearer caller"}}"#;
    let (serving, base) = fixture();
    let given = deployment(&base, false, None);
    let request = send(&given, body, serving).await;
    assert_eq!(
        header_value(&request.head, "authorization").as_deref(),
        Some("Bearer caller")
    );
    assert_eq!(
        header_value(&request.head, "x-body").as_deref(),
        Some("body")
    );
    assert_eq!(
        header_value(&request.head, "openai-organization").as_deref(),
        Some("org-1")
    );
    assert!(!request.body.contains("extra_headers"), "{}", request.body);
    assert!(!request.body.contains("\"headers\""), "{}", request.body);
}

#[rstest]
#[case::sdk_lowercase(false, "content-type", &["application/json", "text/plain"])]
#[case::sdk_canonical(false, "Content-Type", &["text/plain"])]
#[case::base_lowercase(true, "content-type", &["text/plain"])]
#[case::base_canonical(true, "Content-Type", &["text/plain"])]
#[tokio::test]
async fn proxy_content_type_defaults_follow_the_caller_spelling(
    #[case] experimental: bool,
    #[case] name: &str,
    #[case] expected: &[&str],
) {
    let body = format!(
        r#"{{"model":"gpt-4o","messages":[{{"role":"user","content":"hi"}}],"extra_headers":{{"{name}":"text/plain"}}}}"#
    );
    let (serving, base) = fixture();
    let given = deployment(&base, experimental, None);
    let request = send(&given, &body, serving).await;
    assert_eq!(header_values(&request.head, "content-type"), expected);
}

#[tokio::test]
async fn proxy_embedding_without_a_key_is_refused_even_in_experimental_mode() {
    let mut given = deployment("https://proxy.example/v1", false, None);
    given.api_key = None;
    given.regional = Some(runtime());
    let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("text-embedding-3-small"),
        request: support::embedding_request(r#"{"input":"hello"}"#),
    }));
    let error = Provider::Legacy(Legacy::LitellmProxy)
        .prepare(&operation, &given, &support::composition().catalog)
        .expect_err("a keyless experimental embedding is refused");
    assert!(matches!(error, OperationError::MissingApiKey));
}
