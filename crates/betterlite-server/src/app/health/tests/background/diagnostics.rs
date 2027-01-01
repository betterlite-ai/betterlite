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
    let row = format!(
        "  - model_name: diagnostic
    litellm_params: {{model: {model}, api_base: 'http://{}', api_key: key-sensitive}}
    model_info: {{id: diagnostic, mode: {mode}, health_check_max_tokens: 7, health_check_params: {{{options}}}}}",
        upstream.address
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
    let Json::Object(record) = &failed["raw_request_typed_dict"] else {
        panic!("missing diagnostic");
    };
    let written = serde_json::to_string(record).unwrap();
    assert!(!written.contains("key-sensitive"));
    assert!(!written.contains("header-secret"));
    assert!(!written.contains("token-secret"));
    (record.clone(), serde_json::from_str(&sent.body).unwrap())
}

fn object<'record>(record: &'record JsonObject, key: &str) -> &'record JsonObject {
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
        assert_eq!(record["raw_request_api_base"], Json::Text(String::new()));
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
