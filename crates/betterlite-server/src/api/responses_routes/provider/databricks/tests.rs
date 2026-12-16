#![cfg(test)]
#![allow(
    clippy::too_many_lines,
    reason = "each test drives the databricks provider or route through the fixture and checks the whole request and reply"
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_context::non_default_params::Params;
use betterlite_core::api::responses_compact_http::error::ConfigFailure;
use betterlite_core::api::responses_create::deps::CreateCapabilities as _;
use betterlite_core::api::responses_create_http::config::{
    CreateConfig as _, CreateParams, CreateSignRequest, CreateTransformRequest, ExtraBodyRequest,
    Headers, Params as RequestParams,
};
use betterlite_core::api::responses_parameters::error::ResponsesParametersError;
use betterlite_core::api::responses_parameters::provider::ResponsesParamProvider as _;
use betterlite_core::api::vector_store_http_write::error::{BaseLlmException, HeaderMap};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::response_input::ResponsesInput;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object};
use betterlite_provider::data_cloud_dispatch::error::DispatchError;
use betterlite_provider::databricks_auth::error::{DatabricksError, SDK_API_BASE, SDK_CREDENTIALS};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::SecretString;
use tower::ServiceExt as _;

use super::{DatabricksProvider, databricks_failure, dispatch_failure};
use crate::routes::router;
use crate::routes::tests::state_for;
use crate::server::chat_setup::chat_executor;

const RESPONSE: &str = r#"{"id":"resp_databricks","object":"response","created_at":1741476542,"status":"completed","model":"gpt-4o","output":[{"type":"message","id":"msg_databricks","status":"completed","role":"assistant","content":[{"type":"output_text","text":"hello","annotations":[]}]}],"parallel_tool_calls":true,"tools":[],"tool_choice":"auto","usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}}"#;

fn text_environment(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn test_client() -> ProxiedClient {
    let environment = BTreeMap::new();
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("model_list: []\n")
    .expect("the config loads");
    chat_executor(&config, &environment, StdRng::seed_from_u64(1))
        .expect("the executor")
        .client
}

fn provider(
    environment: &BTreeMap<String, String>,
    client: ProxiedClient,
) -> DatabricksProvider<'_> {
    DatabricksProvider::new(environment, client, SecretLookup::environment_only(), Ok)
}

fn params(api_base: Option<&str>, api_key: Option<&str>) -> CreateParams {
    CreateParams {
        api_base: api_base.map(str::to_owned),
        api_key: api_key.map(SecretString::from),
        ssl_verify: None,
        extra: RequestParams::new(),
    }
}

fn base_exception(failure: &ConfigFailure) -> &BaseLlmException {
    failure
        .source
        .downcast_ref::<BaseLlmException>()
        .expect("a provider exception")
}

#[tokio::test]
async fn pat_headers_override_the_fetched_oauth_token() {
    let serving = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            r#"{"access_token":"fetched-token"}"#,
        ),
        Duration::ZERO,
    )
    .expect("the token fixture serves");
    let environment = text_environment(&[
        ("DATABRICKS_CLIENT_ID", "client-id"),
        ("DATABRICKS_CLIENT_SECRET", "client-secret"),
    ]);
    let base = format!("http://{}/serving-endpoints/", serving.address);
    let incoming = Headers::from([(String::from("x-custom"), String::from("yes"))]);
    let resolved = provider(&environment, test_client())
        .validate_environment(incoming, "cloud-gpt", &params(Some(&base), Some("pat-key")))
        .await
        .expect("the headers resolve");
    assert_eq!(
        resolved.get("Authorization"),
        Some(&String::from("Bearer pat-key"))
    );
    assert_eq!(
        resolved.get("Content-Type"),
        Some(&String::from("application/json"))
    );
    assert_eq!(
        resolved.get("User-Agent"),
        Some(&String::from("litellm/1.105.1"))
    );
    assert_eq!(resolved.get("x-custom"), Some(&String::from("yes")));
    let sent = serving.finish().expect("the token request");
    assert_eq!(sent.line, "POST /oidc/v1/token HTTP/1.1");
    assert!(
        sent.head.contains("Basic Y2xpZW50LWlkOmNsaWVudC1zZWNyZXQ="),
        "{}",
        sent.head
    );
    assert!(
        sent.head
            .to_lowercase()
            .contains("content-type: application/x-www-form-urlencoded"),
        "{}",
        sent.head
    );
    assert_eq!(sent.body, "grant_type=client_credentials&scope=all-apis");
}

#[tokio::test]
async fn environment_key_and_base_supply_the_request() {
    let environment = text_environment(&[
        ("DATABRICKS_API_KEY", "env-pat"),
        (
            "DATABRICKS_API_BASE",
            "http://env.example/serving-endpoints/",
        ),
        ("DATABRICKS_USER_AGENT", "partner-x/1.0"),
    ]);
    let request = provider(&environment, test_client());
    let resolved = request
        .validate_environment(Headers::new(), "cloud-gpt", &params(None, None))
        .await
        .expect("the headers resolve");
    assert_eq!(
        resolved.get("Authorization"),
        Some(&String::from("Bearer env-pat"))
    );
    assert_eq!(
        resolved.get("User-Agent"),
        Some(&String::from("partner-x_litellm/1.105.1"))
    );
    assert_eq!(
        request
            .complete_url(&params(None, None))
            .await
            .expect("the URL"),
        "http://env.example/serving-endpoints/responses"
    );
}

#[tokio::test]
async fn explicit_api_base_overrides_the_environment_base() {
    let environment = text_environment(&[("DATABRICKS_API_BASE", "http://env.example/other/")]);
    let request = provider(&environment, test_client());
    assert_eq!(
        request
            .complete_url(&params(
                Some("http://explicit.example/serving-endpoints/"),
                None
            ))
            .await
            .expect("the URL"),
        "http://explicit.example/serving-endpoints/responses"
    );
    assert_eq!(
        request
            .complete_url(&params(None, None))
            .await
            .expect("the URL"),
        "http://env.example/other/responses"
    );
}

#[tokio::test]
async fn missing_key_fails_before_any_provider_call() {
    let environment = BTreeMap::new();
    let failure = provider(&environment, test_client())
        .validate_environment(
            Headers::new(),
            "cloud-gpt",
            &params(Some("http://databricks.example/serving-endpoints/"), None),
        )
        .await
        .expect_err("the key is required");
    let error = base_exception(&failure);
    assert_eq!(error.status_code, 400);
    assert_eq!(error.message, SDK_CREDENTIALS);
    assert!(!error.status_code_is_synthesized);
}

#[tokio::test]
async fn missing_base_fails_url_resolution() {
    let environment = BTreeMap::new();
    let failure = provider(&environment, test_client())
        .complete_url(&params(None, Some("pat-key")))
        .await
        .expect_err("the base is required");
    let error = base_exception(&failure);
    assert_eq!(error.status_code, 400);
    assert_eq!(error.message, SDK_API_BASE);
    assert!(!error.status_code_is_synthesized);
}

#[test]
fn request_transform_strips_the_databricks_prefix() {
    let environment = BTreeMap::new();
    let request = provider(&environment, test_client());
    let input = ResponsesInput::Text(String::from("hello"));
    let optional = Object::new();
    let call_params = params(None, Some("pat-key"));
    let headers = Headers::new();
    let body = request
        .transform_request(&CreateTransformRequest {
            model: "databricks/databricks-gpt-5-nano",
            input: &input,
            optional_params: &optional,
            params: &call_params,
            headers: &headers,
        })
        .expect("the request transforms");
    assert_eq!(
        body.get("model"),
        Some(&PromptJson::Text(String::from("databricks-gpt-5-nano")))
    );
    assert_eq!(
        body.get("input"),
        Some(&PromptJson::Text(String::from("hello")))
    );
}

#[test]
fn map_params_clamps_only_low_integer_output_tokens() {
    let environment = BTreeMap::new();
    let request = provider(&environment, test_client());
    let mut low = Params::new();
    low.insert(
        String::from("max_output_tokens"),
        JsonValue::Number(serde_json::Number::from(5_i32)),
    );
    let mapped = request
        .map_params(&low, "databricks-gpt-5-nano", false)
        .expect("the params map");
    assert_eq!(
        mapped.get("max_output_tokens"),
        Some(&JsonValue::Number(serde_json::Number::from(16_i32)))
    );
    let mut high = Params::new();
    high.insert(
        String::from("max_output_tokens"),
        JsonValue::Number(serde_json::Number::from(64_i32)),
    );
    let kept = request
        .map_params(&high, "databricks-gpt-5-nano", false)
        .expect("the params map");
    assert_eq!(kept.get("max_output_tokens"), high.get("max_output_tokens"));
    let mut text = Params::new();
    text.insert(
        String::from("max_output_tokens"),
        JsonValue::Text(String::from("7")),
    );
    let untouched = request
        .map_params(&text, "databricks-gpt-5-nano", false)
        .expect("the params map");
    assert_eq!(untouched, text);

    let temperature_one = Params::from([(
        String::from("temperature"),
        JsonValue::Number(serde_json::Number::from_f64(1.0_f64).expect("finite value")),
    )]);
    assert_eq!(
        request
            .map_params(&temperature_one, "databricks-gpt-5-nano", false)
            .expect("temperature one is supported"),
        temperature_one
    );
    let null_temperature = Params::from([(String::from("temperature"), JsonValue::Null)]);
    assert_eq!(
        request
            .map_params(&null_temperature, "databricks-gpt-5-nano", false)
            .expect("null temperature is left unchanged"),
        null_temperature
    );
}

#[test]
fn non_gpt5_models_keep_sampling_params() {
    let environment = BTreeMap::new();
    let request = provider(&environment, test_client());
    let params: Params =
        serde_json::from_str(r#"{"temperature":0.5,"top_p":0.9}"#).expect("the params parse");
    assert_eq!(
        request
            .map_params(&params, "databricks/databricks-llama-3-1-70b", false)
            .expect("non GPT-5 models allow these sampling params"),
        params
    );
}

#[rstest]
#[case::temperature("temperature", 0.5_f64)]
#[case::top_p("top_p", 0.9_f64)]
fn gpt5_sampling_params_are_rejected(#[case] name: &str, #[case] sample: f64) {
    let environment = BTreeMap::new();
    let request = provider(&environment, test_client());
    let value = JsonValue::Number(
        serde_json::Number::from_f64(sample).expect("the sample value is finite"),
    );
    let params = Params::from([(String::from(name), value)]);
    let error = request
        .map_params(&params, "databricks/databricks-gpt-5-nano", false)
        .expect_err("GPT-5 sampling is unsupported without none-effort capability");
    let ResponsesParametersError::UnsupportedParams {
        provider,
        model,
        params: unsupported,
    } = error
    else {
        panic!("the route returns an unsupported-parameters error");
    };
    assert_eq!(provider, "databricks");
    assert_eq!(model, "databricks-gpt-5-nano");
    assert_eq!(unsupported, name);
}

#[test]
fn gpt5_sampling_params_are_dropped_when_requested() {
    let environment = BTreeMap::new();
    let request = provider(&environment, test_client());
    let params = Params::from([
        (
            String::from("temperature"),
            JsonValue::Number(serde_json::Number::from_f64(0.5_f64).expect("finite value")),
        ),
        (
            String::from("top_p"),
            JsonValue::Number(serde_json::Number::from_f64(0.9_f64).expect("finite value")),
        ),
    ]);
    let dropped = request
        .map_params(&params, "databricks/databricks-gpt-5-nano", true)
        .expect("drop_params removes unsupported sampling fields");
    assert!(!dropped.contains_key("temperature"));
    assert!(!dropped.contains_key("top_p"));
}

#[test]
fn gpt5_none_effort_does_not_bypass_databricks_sampling_restrictions() {
    let environment = BTreeMap::new();
    let request = provider(&environment, test_client());
    let with_none_effort: Params =
        serde_json::from_str(r#"{"temperature":0.5,"reasoning":{"effort":"none"}}"#)
            .expect("the params parse");
    assert!(matches!(
        request.map_params(&with_none_effort, "databricks/databricks-gpt-5-nano", false),
        Err(ResponsesParametersError::UnsupportedParams { .. })
    ));
}

#[test]
fn databricks_gpt_5_1_default_none_sampling_deviation_is_documented() {
    let environment = BTreeMap::new();
    let request = provider(&environment, test_client());
    let params: Params =
        serde_json::from_str(r#"{"temperature":0.5,"top_p":0.9}"#).expect("the params parse");
    assert!(matches!(
        request.map_params(&params, "databricks/gpt-5.1", false),
        Err(ResponsesParametersError::UnsupportedParams { .. })
    ));
}

#[test]
fn provider_metadata_and_default_hooks_reach_the_databricks_operation() {
    let environment = BTreeMap::new();
    let request = provider(&environment, test_client());
    assert_eq!(request.name(), "databricks");
    assert!(
        request
            .supported_params("databricks-gpt-5-nano")
            .expect("the params")
            .is_some_and(|names| names.iter().any(|name| name == "max_output_tokens"))
    );
    assert!(request.supports_native_file_search());
    assert!(!request.should_fake_stream("databricks-gpt-5-nano", Some(true), "databricks"));
    let headers = Headers::from([(String::from("x-one"), String::from("1"))]);
    let optional = RequestParams::new();
    let mut body = Object::new();
    body.insert(
        String::from("input"),
        PromptJson::Text(String::from("hello")),
    );
    let call_params = params(None, Some("pat-key"));
    let signed = request
        .sign_request(&CreateSignRequest {
            headers: &headers,
            optional_params: &optional,
            request_data: &body,
            api_base: "http://databricks.example/serving-endpoints/",
            api_key: None,
            model: "databricks-gpt-5-nano",
            stream: true,
            fake_stream: None,
        })
        .expect("the request signs");
    assert_eq!(signed.headers, headers);
    assert_eq!(signed.body, None);
    let extra = request
        .transform_extra_body(&ExtraBodyRequest {
            extra_body: &body,
            request: &body,
            model: "databricks-gpt-5-nano",
            params: &call_params,
        })
        .expect("the body maps");
    assert_eq!(extra, body);
    let error = request.error_class("upstream failed", 429, HeaderMap::new());
    assert_eq!(error.status_code, 429);
    assert_eq!(error.message, "upstream failed");
    assert!(!error.status_code_is_synthesized);
}

#[test]
fn normalize_request_uses_the_configured_normalizer() {
    let environment = BTreeMap::new();
    let request = DatabricksProvider::new(
        &environment,
        test_client(),
        SecretLookup::environment_only(),
        |mut data| {
            data.insert(String::from("normalized"), PromptJson::Bool(true));
            Ok(data)
        },
    );
    let mut body = Object::new();
    body.insert(
        String::from("input"),
        PromptJson::Text(String::from("hello")),
    );
    let mapped = request
        .normalize_request(body)
        .expect("the request normalizes");
    assert_eq!(mapped.get("normalized"), Some(&PromptJson::Bool(true)));
    assert_eq!(
        mapped.get("input"),
        Some(&PromptJson::Text(String::from("hello")))
    );
}

#[test]
fn provider_failures_keep_status_message_and_headers() {
    let error = DatabricksError {
        status_code: 418,
        message: String::from("teapot"),
        headers: Some(BTreeMap::from([(
            String::from("retry-after"),
            String::from("3"),
        )])),
    };
    let failure = databricks_failure(error);
    let base = base_exception(&failure);
    assert_eq!(base.status_code, 418);
    assert_eq!(base.message, "teapot");
    assert_eq!(
        base.headers.get("retry-after"),
        Some(&Json::Text(String::from("3")))
    );
    assert!(!base.status_code_is_synthesized);
    let dispatch_error = DispatchError::FieldType { field: "api_key" };
    let dispatched = dispatch_failure(&dispatch_error);
    assert!(
        dispatched
            .source
            .downcast_ref::<BaseLlmException>()
            .is_none()
    );
    assert_eq!(dispatched.to_string(), "the api_key value must be a string");
}

#[rstest]
#[case::temperature(r#"{"model":"cloud-gpt","input":"hello","temperature":0.5}"#)]
#[case::top_p(r#"{"model":"cloud-gpt","input":"hello","top_p":0.9}"#)]
#[tokio::test]
async fn databricks_route_reaches_serving_endpoints_responses_once(
    #[case] invalid_body: &'static str,
) {
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], RESPONSE),
        Duration::ZERO,
    )
    .expect("the upstream serves");
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&format!(
        "model_list:\n  - model_name: cloud-gpt\n    litellm_params:\n      model: databricks/databricks-gpt-5-nano\n      api_base: 'http://{}/serving-endpoints/'\n      api_key: sk-databricks-fixture\ngeneral_settings:\n  master_key: sk-cloud-test\nrouter_settings:\n  num_retries: 0\n",
        upstream.address
    ))
    .expect("the config loads");
    let app = router(
        state_for(&config),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    );
    let invalid_response = app
        .clone()
        .oneshot(
            Request::post("/v1/responses")
                .header("authorization", "Bearer sk-cloud-test")
                .header("content-type", "application/json")
                .body(Body::from(invalid_body))
                .expect("the request builds"),
        )
        .await
        .expect("the route answers");
    assert_eq!(invalid_response.status(), StatusCode::BAD_REQUEST);
    let response = app
        .oneshot(
            Request::post("/v1/responses")
                .header("authorization", "Bearer sk-cloud-test")
                .header("content-type", "application/json")
                .header("x-litellm-call-id", "call-cloud-gpt")
                .body(Body::from(r#"{"model":"cloud-gpt","input":"hello"}"#))
                .expect("the request builds"),
        )
        .await
        .expect("the route answers");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("x-litellm-call-id")
            .map(|value| value.to_str().expect("header text")),
        Some("call-cloud-gpt")
    );
    let bytes = to_bytes(response.into_body(), 0x0001_0000)
        .await
        .expect("the body reads");
    let body: Json = serde_json::from_slice(&bytes).expect("the response is JSON");
    let Json::Object(fields) = body else {
        panic!("expected a Responses object")
    };
    assert_eq!(
        fields.get("id"),
        Some(&Json::Text(String::from("resp_databricks")))
    );
    let sent = upstream.finish().expect("the upstream request");
    assert_eq!(sent.line, "POST /serving-endpoints/responses HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(
        head.contains("authorization: bearer sk-databricks-fixture"),
        "{}",
        sent.head
    );
    assert!(
        head.contains("content-type: application/json"),
        "{}",
        sent.head
    );
    let sent_body: Json = serde_json::from_str(&sent.body).expect("the request is JSON");
    let Json::Object(sent_fields) = sent_body else {
        panic!("expected a request object")
    };
    assert_eq!(
        sent_fields.get("model"),
        Some(&Json::Text(String::from("databricks-gpt-5-nano")))
    );
    assert_eq!(
        sent_fields.get("input"),
        Some(&Json::Text(String::from("hello")))
    );
}
