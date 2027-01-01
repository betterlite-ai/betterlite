use axum::Router;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redact::structured::REDACTED;
use rstest::rstest;
use serde_json::Number;

use super::{
    DENIED, config, get_health, install_deployments, mount, provider, published, start, state_for,
    stop,
};

async fn failed_probe(model: &str, mode: &str, options: &str) -> (JsonObject, JsonObject) {
    let upstream = provider("401 Unauthorized", DENIED);
    let base = format!("http://{}", upstream.address);
    let row = format!(
        "  - model_name: diagnostic
    litellm_params: {{model: {model}, api_base: '{base}', api_key: key-sensitive}}
    model_info: {{id: diagnostic, mode: {mode}, health_check_max_tokens: 7, health_check_params: {{{options}}}}}"
    );
    let settings = "background_health_checks: true\n  health_check_details: true\nlitellm_settings: {api_version: '2024-06-01'}";
    let state = state_for(&config(settings, &row));
    install_deployments(&state, &row);
    let app = mount(Router::new(), &state);
    start(&state).await.unwrap();
    published(&state, 1).await;
    stop(&state).await;
    let sent = upstream.finish().unwrap();
    let report = get_health(app).await;
    let failed = &report.unhealthy_endpoints[0];
    let record = object(failed, "raw_request_typed_dict");
    if mode == "completion" {
        assert_eq!(record["raw_request_api_base"], Json::Text(base));
    }
    if options.contains("api_version: v1") {
        assert!(sent.line.contains("/openai/v1/embeddings"));
        assert!(sent.head.contains("Bearer key-sensitive"));
    }
    let written = serde_json::to_string(record).unwrap();
    assert!(!written.contains("key-sensitive"));
    assert!(!written.contains("header-secret"));
    assert!(!written.contains("token-secret"));
    (record.clone(), serde_json::from_str(&sent.body).unwrap())
}

#[rstest]
#[case::scoped_only("")]
#[case::override_default("extra_headers: {x-health-source: default}, ")]
#[tokio::test]
async fn background_loop_bridge_keeps_only_matching_provider_headers(#[case] defaults: &str) {
    let scoped = "provider_specific_header: [
        {custom_llm_provider: openai, extra_headers: {x-health-source: scoped, x-api-key: header-secret}},
        {custom_llm_provider: azure, extra_headers: {x-health-source: other}}]";
    let params = format!("{defaults}{scoped}");
    let (record, _) = failed_probe("openai/gpt-4o-mini", "completion", &params).await;
    let headers = object(object(&record, "raw_request_body"), "extra_headers");
    assert_eq!(headers["x-health-source"], Json::Text("scoped".to_owned()));
    assert_eq!(headers["x-api-key"], Json::Text(REDACTED.to_owned()));
}

#[rstest]
#[case::azure_bridge("azure/gpt-4o-mini", "completion", "")]
#[case::drop_body(
    "azure/gpt-4o-mini",
    "completion",
    "azure_ad_token: token-secret, additional_drop_params: [extra_body]"
)]
#[case::drop_token(
    "azure/gpt-4o-mini",
    "completion",
    "azure_ad_token: token-secret, additional_drop_params: [azure_ad_token]"
)]
#[case::azure_v1("azure/text-embedding-3-small", "embedding", "api_version: v1")]
#[tokio::test]
async fn background_loop_azure_key_only_reports_no_ad_token(
    #[case] model: &str,
    #[case] mode: &str,
    #[case] params: &str,
) {
    let (record, sent) = failed_probe(model, mode, params).await;
    let headers = object(&record, "raw_request_headers");
    assert!(!headers.contains_key("Authorization"));
    assert!(matches!(&headers["api_key"], Json::Text(key) if key.contains("****")));
    assert_eq!(headers["azure_ad_token"], Json::Null);
    if mode == "completion" {
        assert_eq!(
            object(&record, "raw_request_body")["messages"],
            sent["messages"]
        );
    } else {
        assert_eq!(record["raw_request_api_base"], Json::Text(String::new()));
    }
}

#[tokio::test]
async fn background_loop_bridge_logs_the_mapped_reasoning_limit() {
    let (record, sent) = failed_probe("openai/o3-mini", "completion", "").await;
    let body = object(&record, "raw_request_body");
    assert_eq!(
        sent["max_completion_tokens"],
        Json::Number(Number::from(7_u32))
    );
    assert_eq!(body["max_completion_tokens"], sent["max_completion_tokens"]);
    assert!(!body.contains_key("max_tokens"));
}

#[rstest]
#[case::supplied("suffix: end", Some("end"))]
#[case::dropped("suffix: end, additional_drop_params: [suffix]", None)]
#[tokio::test]
async fn background_loop_bridge_logs_sent_extensions_under_extra_body(
    #[case] params: &str,
    #[case] expected: Option<&str>,
) {
    let (record, sent) = failed_probe("openai/gpt-4o-mini", "completion", params).await;
    let body = object(&record, "raw_request_body");
    assert_eq!(
        sent.get("suffix"),
        expected.map(|text| Json::Text(text.to_owned())).as_ref()
    );
    assert_eq!(object(body, "extra_body").get("suffix"), sent.get("suffix"));
    assert!(!body.contains_key("suffix"));
}

#[tokio::test]
async fn background_loop_bridge_omits_explicit_default_stream() {
    let (record, _) = failed_probe("openai/gpt-4o-mini", "completion", "stream: false").await;
    assert!(!object(&record, "raw_request_body").contains_key("stream"));
}

#[rstest]
#[case::lower("none")]
#[case::mixed("NoNe")]
#[tokio::test]
async fn background_loop_embedding_omits_the_encoding_sentinel(#[case] format: &str) {
    let params = format!("encoding_format: {format}");
    let (record, sent) = failed_probe("openai/text-embedding-3-small", "embedding", &params).await;
    assert!(!sent.contains_key("encoding_format"));
    assert_eq!(object(&record, "raw_request_body"), &sent);
}

#[rstest]
#[case::omitted("", None, "base64")]
#[case::explicit_default("encoding_format: base64", Some("base64"), "base64")]
#[case::explicit_float("encoding_format: float", Some("float"), "float")]
#[tokio::test]
async fn background_loop_azure_embedding_logs_only_requested_encoding(
    #[case] params: &str,
    #[case] requested: Option<&str>,
    #[case] wire: &str,
) {
    let (record, sent) = failed_probe("azure/text-embedding-3-small", "embedding", params).await;
    let body = object(&record, "raw_request_body");
    assert_eq!(
        body.get("encoding_format"),
        requested.map(|value| Json::Text(value.to_owned())).as_ref()
    );
    assert_eq!(sent["encoding_format"], Json::Text(wire.to_owned()));
}

#[rstest]
#[case::native("openai/gpt-3.5-turbo-instruct", "")]
#[case::bridge("openai/gpt-4o-mini", "")]
#[case::native_drop(
    "openai/gpt-3.5-turbo-instruct",
    "additional_drop_params: [extra_body]"
)]
#[case::bridge_drop("openai/gpt-4o-mini", "additional_drop_params: [extra_body]")]
#[case::native_drop_supplied(
    "openai/gpt-3.5-turbo-instruct",
    "additional_drop_params: [extra_body], extra_body: {min_tokens: 2}"
)]
#[case::bridge_drop_supplied(
    "openai/gpt-4o-mini",
    "additional_drop_params: [extra_body], extra_body: {min_tokens: 2}"
)]
#[tokio::test]
async fn background_loop_completion_preserves_empty_sdk_extra_body(
    #[case] model: &str,
    #[case] params: &str,
) {
    let (record, sent) = failed_probe(model, "completion", params).await;
    let body = object(&record, "raw_request_body");
    assert_eq!(body["max_tokens"], Json::Number(Number::from(7_u32)));
    if params.is_empty() {
        assert!(object(body, "extra_body").is_empty());
    } else {
        assert!(!body.contains_key("extra_body"));
    }
    assert!(!sent.contains_key("extra_body"));
}

pub(super) fn object<'record>(record: &'record JsonObject, key: &str) -> &'record JsonObject {
    let Json::Object(fields) = &record[key] else {
        panic!("missing {key}");
    };
    fields
}

#[tokio::test]
async fn background_loop_masks_compact_api_keys_in_failed_embeddings() {
    let params = "extra_headers: {X-ApiKey: header-secret, x-health-source: operator}";
    let (record, _) = failed_probe("openai/text-embedding-3-small", "embedding", params).await;
    let headers = object(object(&record, "raw_request_body"), "extra_headers");
    assert_eq!(headers["X-ApiKey"], Json::Text(REDACTED.to_owned()));
    assert_eq!(
        headers["x-health-source"],
        Json::Text("operator".to_owned())
    );
}

#[tokio::test]
async fn background_loop_records_native_arguments_before_sdk_overrides() {
    let params = "extra_body: {max_tokens: 3}, provider_specific_header: {custom_llm_provider: text-completion-openai, extra_headers: {x-health-source: scoped, x-api-key: header-secret}}";
    let (record, sent) = failed_probe("openai/gpt-3.5-turbo-instruct", "completion", params).await;
    let body = object(&record, "raw_request_body");
    let headers = object(&record, "raw_request_headers");
    let extra = object(body, "extra_body");
    assert_eq!(body["max_tokens"], Json::Number(Number::from(7_u32)));
    assert_eq!(extra["max_tokens"], Json::Number(Number::from(3_u32)));
    assert_eq!(sent["max_tokens"], extra["max_tokens"]);
    assert_eq!(headers["x-health-source"], Json::Text("scoped".to_owned()));
    assert_eq!(
        object(body, "extra_headers")["x-health-source"],
        headers["x-health-source"]
    );
    assert!(headers.contains_key("x-api-key"));
}

#[rstest]
#[case::openai("openai/text-embedding-3-small", "embedding", "input", false)]
#[case::azure("azure/text-embedding-3-small", "embedding", "input", false)]
#[case::azure_token("azure/text-embedding-3-small", "embedding", "input", true)]
#[case::azure_bridge_token("azure/gpt-4o-mini", "completion", "messages", true)]
#[case::bridge("openai/gpt-4o-mini", "completion", "messages", false)]
#[tokio::test]
async fn background_loop_preserves_provider_pre_call_headers(
    #[case] model: &str,
    #[case] mode: &str,
    #[case] input: &str,
    #[case] token_given: bool,
) {
    let mut params =
        "extra_headers: {x-health-source: operator, x-api-key: header-secret}".to_owned();
    if token_given {
        params.push_str(", azure_ad_token: token-secret");
    }
    let (record, sent) = failed_probe(model, mode, &params).await;
    let body = object(&record, "raw_request_body");
    assert_eq!(body[input], sent[input]);
    assert_eq!(
        object(body, "extra_headers")["x-health-source"],
        Json::Text("operator".to_owned())
    );
    let headers = object(&record, "raw_request_headers");
    if model.starts_with("azure/") {
        if mode == "embedding" {
            assert_eq!(record["raw_request_api_base"], Json::Text(String::new()));
        }
        assert!(matches!(&headers["api_key"], Json::Text(key) if key.contains("****")));
        let token = &headers["azure_ad_token"];
        if token_given {
            assert!(matches!(token, Json::Text(value) if value.contains("****")));
        } else {
            assert_eq!(token, &Json::Null);
        }
    } else if mode == "embedding" {
        assert!(headers.is_empty());
    } else {
        assert!(matches!(&headers["Authorization"], Json::Text(key) if key.contains("****")));
    }
}
