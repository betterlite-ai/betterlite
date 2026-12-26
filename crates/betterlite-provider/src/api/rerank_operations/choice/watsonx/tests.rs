#![cfg(test)]
#![allow(
    clippy::too_many_lines,
    reason = "each test drives the watsonx operation through the fixture and checks the upstream request and reply together"
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::rerank_provider_plan::call::ReturnDocuments;
use betterlite_core::api::rerank_provider_plan::dispatch::{Headers, Params, SendRequest};
use betterlite_core::api::rerank_provider_plan::selection::SelectedConfig;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::RerankDocument;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::SecretString;
use serde_json::Number;
use tokio::sync::Mutex as AsyncMutex;

use super::{RouteConfig, authenticate, map_options, send};
use crate::api::rerank_contracts::{
    BaseRerankConfig as _, OptionalRerankParams, ReturnDocuments as ProviderReturnDocuments,
};
use crate::enterprise_ml_dispatch::watsonx::rerank_config;

const MODEL: &str = "cross-encoder/ms-marco-minilm-l-12-v2";
const INIT: &str = r#"{"model":"rerank-test","call_type":"rerank","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":"fn-1","litellm_trace_id":"trace-1"}"#;
const REPLY: &str = r#"{"id":"rerank-fixed","results":[{"index":1,"score":0.2,"input":{"text":"b"}},{"index":0,"score":0.9,"input":"a"}],"input_token_count":7}"#;

fn proxied() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
        .expect("the proxy policy resolves");
    ProxiedClient::outbound(&Arc::new(policy)).expect("the proxied client builds")
}

// WATSONX_TOKEN in the live map, read with no manager configured
fn token_secrets() -> LiveSecrets {
    let environment = BTreeMap::from([(String::from("WATSONX_TOKEN"), String::from("envtoken"))]);
    LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(environment)),
    }
}

fn logging_state(redactor: &Redactor) -> LoggingState {
    let mut context = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut context,
        settings: CorrelationSettings::default(),
    };
    LoggingState::new(
        serde_json::from_str(INIT).expect("the logging init parses"),
        setup,
        redactor,
        || String::from("generated"),
        Duration::default,
    )
    .expect("the logging state builds")
}

fn options<'input>(
    documents: &'input [RerankDocument],
    non_default_params: &'input mut Params,
) -> OptionalRerankParams<'input> {
    OptionalRerankParams {
        model: MODEL,
        drop_params: false,
        query: "q",
        documents,
        custom_llm_provider: Some("watsonx"),
        top_n: Some(1),
        rank_fields: None,
        return_documents: ProviderReturnDocuments::Value(true),
        max_chunks_per_doc: None,
        max_tokens_per_doc: Some(16),
        instruction: None,
        non_default_params: Some(non_default_params),
    }
}

fn documents() -> Vec<RerankDocument> {
    vec![
        RerankDocument::Text(String::from("a")),
        RerankDocument::Text(String::from("b")),
    ]
}

#[test]
fn maps_watsonx_rerank_options() {
    let docs = documents();
    let mut non_default =
        Params::from([(String::from("project_id"), Json::Text(String::from("p-1")))]);
    let mapped = map_options(
        proxied(),
        options(&docs, &mut non_default),
        MODEL,
        "watsonx",
    )
    .expect("the options map");
    assert_eq!(
        mapped.get("project_id"),
        Some(&Json::Text(String::from("p-1")))
    );
    assert_eq!(mapped.get("query"), Some(&Json::Text(String::from("q"))));
    let Some(Json::Object(parameters)) = mapped.get("parameters") else {
        panic!("parameters object");
    };
    let Some(Json::Object(return_options)) = parameters.get("return_options") else {
        panic!("return_options object");
    };
    assert_eq!(
        return_options.get("top_n"),
        Some(&Json::Number(Number::from(1_i64)))
    );
    assert_eq!(return_options.get("inputs"), Some(&Json::Bool(true)));
    assert_eq!(
        parameters.get("truncate_input_tokens"),
        Some(&Json::Number(Number::from(16_i64)))
    );
    let Some(Json::List(inputs)) = mapped.get("inputs") else {
        panic!("inputs list");
    };
    assert_eq!(inputs.len(), 2);
}

#[tokio::test]
async fn sends_watsonx_rerank_and_transforms_the_reply() {
    let answer = reply("200 OK", &[("content-type", "application/json")], REPLY);
    let serving = serve(answer, Duration::ZERO).expect("the fixture serves");
    let base = format!("http://{}", serving.address);
    let secrets = token_secrets();
    let docs = documents();
    let mut non_default =
        Params::from([(String::from("project_id"), Json::Text(String::from("p-1")))]);
    let mapped = map_options(
        proxied(),
        options(&docs, &mut non_default),
        MODEL,
        "watsonx",
    )
    .expect("the options map");
    let empty = Params::new();
    let headers = Headers::new();
    let key = SecretString::from(String::from("sk-test"));
    let request = SendRequest {
        config: SelectedConfig::Watsonx,
        provider: "watsonx",
        model: MODEL,
        query: "q",
        documents: &docs,
        optional_params: &mapped,
        litellm_params: &empty,
        generic_params: &empty,
        api_key: Some(&key),
        api_base: Some(base.as_str()),
        headers: &headers,
        timeout_seconds: None,
        is_async: true,
        top_n: Some(1),
        rank_fields: None,
        return_documents: ReturnDocuments::Value(true),
        max_chunks_per_doc: None,
        max_tokens_per_doc: Some(16),
        instruction: None,
    };
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor builds");
    let mut state = logging_state(&redactor);
    let client = proxied();
    let response = send(&secrets, &client, &redactor, request, &mut state)
        .await
        .expect("the call succeeds");
    assert_eq!(response.id.as_deref(), Some("rerank-fixed"));
    let results = response.results.expect("results");
    assert_eq!(
        results
            .iter()
            .map(|result| result.index)
            .collect::<Vec<_>>(),
        vec![1, 0]
    );
    assert_eq!(
        results[0].document.as_ref().map(|doc| doc.text.as_str()),
        Some("b")
    );
    let tokens = response
        .meta
        .expect("meta")
        .tokens
        .expect("tokens set")
        .expect("tokens value");
    assert_eq!(tokens.input_tokens, Some(Some(7_i64)));
    let sent = serving.finish().expect("the upstream request");
    assert_eq!(
        sent.line,
        "POST /ml/v1/text/rerank?version=2024-03-13 HTTP/1.1"
    );
    let head = sent.head.to_lowercase();
    assert!(
        head.contains("authorization: bearer envtoken"),
        "{}",
        sent.head
    );
    assert!(
        head.contains("content-type: application/json"),
        "{}",
        sent.head
    );
    assert!(head.contains("accept: application/json"), "{}", sent.head);
    let parsed_body: Json = serde_json::from_str(&sent.body).expect("the body is JSON");
    let Json::Object(body) = parsed_body else {
        panic!("the body is an object");
    };
    assert_eq!(body.get("model_id"), Some(&Json::Text(String::from(MODEL))));
    assert_eq!(
        body.get("project_id"),
        Some(&Json::Text(String::from("p-1")))
    );
    assert!(body.contains_key("inputs"));
    assert!(body.contains_key("parameters"));
}

#[tokio::test]
async fn missing_project_or_space_fails_with_401_before_the_request() {
    let serving = serve(reply("200 OK", &[], REPLY), Duration::ZERO).expect("the fixture serves");
    let base = format!("http://{}", serving.address);
    let secrets = token_secrets();
    let docs = documents();
    let mut non_default = Params::new();
    let mapped = map_options(
        proxied(),
        options(&docs, &mut non_default),
        MODEL,
        "watsonx",
    )
    .expect("the options map");
    let empty = Params::new();
    let headers = Headers::new();
    let key = SecretString::from(String::from("sk-test"));
    let request = SendRequest {
        config: SelectedConfig::Watsonx,
        provider: "watsonx",
        model: MODEL,
        query: "q",
        documents: &docs,
        optional_params: &mapped,
        litellm_params: &empty,
        generic_params: &empty,
        api_key: Some(&key),
        api_base: Some(base.as_str()),
        headers: &headers,
        timeout_seconds: None,
        is_async: true,
        top_n: Some(1),
        rank_fields: None,
        return_documents: ReturnDocuments::Value(true),
        max_chunks_per_doc: None,
        max_tokens_per_doc: Some(16),
        instruction: None,
    };
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor builds");
    let mut state = logging_state(&redactor);
    let client = proxied();
    let failure = send(&secrets, &client, &redactor, request, &mut state)
        .await
        .expect_err("the call refuses without an id");
    assert_eq!(failure.status_code, Some(401));
    assert_eq!(failure.exception_type, "WatsonxError");
    assert!(
        failure
            .error_str
            .contains("project_id and space_id not set")
    );
    assert!(matches!(serving.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn upstream_provider_error_keeps_its_status_and_type() {
    let answer = reply(
        "400 Bad Request",
        &[("content-type", "application/json")],
        r#"{"errors":[{"code":"bad_request","message":"bad"}]}"#,
    );
    let serving = serve(answer, Duration::ZERO).expect("the fixture serves");
    let base = format!("http://{}", serving.address);
    let secrets = token_secrets();
    let docs = documents();
    let mut non_default =
        Params::from([(String::from("project_id"), Json::Text(String::from("p-1")))]);
    let mapped = map_options(
        proxied(),
        options(&docs, &mut non_default),
        MODEL,
        "watsonx",
    )
    .expect("the options map");
    let empty = Params::new();
    let headers = Headers::new();
    let key = SecretString::from(String::from("sk-test"));
    let request = SendRequest {
        config: SelectedConfig::Watsonx,
        provider: "watsonx",
        model: MODEL,
        query: "q",
        documents: &docs,
        optional_params: &mapped,
        litellm_params: &empty,
        generic_params: &empty,
        api_key: Some(&key),
        api_base: Some(base.as_str()),
        headers: &headers,
        timeout_seconds: None,
        is_async: true,
        top_n: Some(1),
        rank_fields: None,
        return_documents: ReturnDocuments::Value(true),
        max_chunks_per_doc: None,
        max_tokens_per_doc: Some(16),
        instruction: None,
    };
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor builds");
    let mut state = logging_state(&redactor);
    let client = proxied();
    let failure = send(&secrets, &client, &redactor, request, &mut state)
        .await
        .expect_err("the provider refuses");
    assert_eq!(failure.status_code, Some(400));
    assert_eq!(failure.exception_type, "BaseLLMException");
    let sent = serving.finish().expect("the upstream request");
    assert!(
        sent.line
            .starts_with("POST /ml/v1/text/rerank?version=2024-03-13 ")
    );
}

#[tokio::test]
async fn invalid_api_version_fails_before_the_request() {
    let serving = serve(reply("200 OK", &[], REPLY), Duration::ZERO).expect("the fixture serves");
    let base = format!("http://{}", serving.address);
    let secrets = token_secrets();
    let docs = documents();
    let mut non_default =
        Params::from([(String::from("project_id"), Json::Text(String::from("p-1")))]);
    let mut mapped = map_options(
        proxied(),
        options(&docs, &mut non_default),
        MODEL,
        "watsonx",
    )
    .expect("the options map");
    mapped.insert(
        String::from("api_version"),
        Json::Number(Number::from(1_i64)),
    );
    let empty = Params::new();
    let headers = Headers::new();
    let key = SecretString::from(String::from("sk-test"));
    let request = SendRequest {
        config: SelectedConfig::Watsonx,
        provider: "watsonx",
        model: MODEL,
        query: "q",
        documents: &docs,
        optional_params: &mapped,
        litellm_params: &empty,
        generic_params: &empty,
        api_key: Some(&key),
        api_base: Some(base.as_str()),
        headers: &headers,
        timeout_seconds: None,
        is_async: true,
        top_n: Some(1),
        rank_fields: None,
        return_documents: ReturnDocuments::Value(true),
        max_chunks_per_doc: None,
        max_tokens_per_doc: Some(16),
        instruction: None,
    };
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor builds");
    let mut state = logging_state(&redactor);
    let client = proxied();
    let failure = send(&secrets, &client, &redactor, request, &mut state)
        .await
        .expect_err("the version is refused");
    assert_eq!(failure.exception_type, "ValueError");
    assert!(failure.error_str.contains("api_version must be a string"));
    assert!(matches!(serving.finish(), Err(FixtureError::NoRequest)));
}

#[test]
fn supported_rerank_params_match_litellm() {
    let environment = BTreeMap::new();
    let auth = authenticate(&environment, proxied(), MODEL, "watsonx").expect("the auth builds");
    let config = RouteConfig {
        proxy: rerank_config(&auth),
        headers: Headers::new(),
        url: String::new(),
        body: Params::new(),
    };
    assert_eq!(
        config.supported_rerank_params(MODEL),
        vec![
            String::from("query"),
            String::from("documents"),
            String::from("top_n"),
            String::from("return_documents"),
            String::from("max_tokens_per_doc")
        ]
    );
}
