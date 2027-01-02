use axum::Router;
use betterlite_http_fixture::request::Request;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redact::structured::REDACTED;
use rstest::rstest;
use serde_json::Number;

use super::{
    DENIED, assert_denied, config, get_health, install_deployments, managed_key, mount, provider,
    published, start, state_for, stop,
};

const LIVE_TOKEN: &str = "azure_ad_token: token-secret, additional_drop_params: [azure_ad_token]";
const EXTRA_HEADERS: &str = "extra_headers: {X-ApiKey: header-secret, x-health-source: operator}";

async fn failed_probe(model: &str, mode: &str, options: &str) -> JsonObject {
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
    let reader =
        (options == LIVE_TOKEN).then(|| managed_key(&state, "AZURE_AD_TOKEN", "managed-secret"));
    let app = mount(Router::new(), &state);
    start(&state).await.unwrap();
    published(&state, 1).await;
    stop(&state).await;
    let sent = upstream.finish().unwrap();
    if let Some(manager) = reader {
        let reads = manager.reads.lock().unwrap();
        assert!(reads.iter().any(|name| name == "AZURE_AD_TOKEN"));
    }
    let report = get_health(app).await;
    let failed = &report.unhealthy_endpoints[0];
    assert_denied(failed, "diagnostic");
    let record = object(failed, "raw_request_typed_dict");
    assert_wire_request(record, &base, &sent);
    record.clone()
}

fn assert_wire_request(record: &JsonObject, base: &str, sent: &Request) {
    let path = sent.line.split_whitespace().nth(1).unwrap();
    assert_eq!(
        record["raw_request_api_base"],
        Json::Text(format!("{base}{path}"))
    );
    let body: JsonObject = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(object(record, "raw_request_body"), &body);
    let written = serde_json::to_string(record).unwrap();
    assert!(!written.contains("key-sensitive"));
    assert!(!written.contains("header-secret"));
    assert!(!written.contains("token-secret"));
    assert!(!written.contains("managed-secret"));
    let headers = object(record, "raw_request_headers");
    let head = sent.head.to_ascii_lowercase();
    assert_eq!(
        headers["content-type"],
        Json::Text("application/json".to_owned())
    );
    assert!(headers.contains_key("authorization") || headers.contains_key("api-key"));
    for name in ["authorization", "api-key", "x-api-key", "x-apikey"] {
        let present = head.contains(&format!("\r\n{name}:"));
        assert_eq!(headers.contains_key(name), present, "{name}");
        if present {
            assert_eq!(headers[name], Json::Text(REDACTED.to_owned()));
        }
    }
    let source = head
        .lines()
        .find_map(|line| line.strip_prefix("x-health-source: "));
    assert_eq!(
        headers.get("x-health-source"),
        source.map(|value| Json::Text(value.to_owned())).as_ref()
    );
    assert!(!headers.contains_key("api_key"));
    assert!(!headers.contains_key("azure_ad_token"));
}

fn object<'record>(record: &'record JsonObject, key: &str) -> &'record JsonObject {
    let Json::Object(fields) = &record[key] else {
        panic!("missing {key}");
    };
    fields
}

#[tokio::test]
async fn background_loop_failed_chat_records_the_wire_request() {
    let record = failed_probe("openai/gpt-4o-mini", "chat", EXTRA_HEADERS).await;
    assert!(object(&record, "raw_request_body").contains_key("messages"));
    assert!(object(&record, "raw_request_headers").contains_key("x-apikey"));
}

#[rstest]
#[case::defaults("", 7)]
#[case::overridden("extra_body: {max_tokens: 3}", 3)]
#[case::dropped("additional_drop_params: [extra_body], extra_body: {min_tokens: 2}", 7)]
#[case::custom_headers(
    "headers: {x-health-source: operator, x-api-key: header-secret}, min_tokens: 2",
    7
)]
#[case::extra_headers(
    "extra_headers: {x-health-source: operator, x-api-key: header-secret}",
    7
)]
#[case::merged_headers(
    "headers: {x-health-source: overridden, x-api-key: header-secret}, extra_headers: {x-health-source: operator}, min_tokens: 2",
    7
)]
#[case::scoped(
    "provider_specific_header: {custom_llm_provider: text-completion-openai, extra_headers: {x-health-source: operator, x-api-key: header-secret}}",
    7
)]
#[tokio::test]
async fn background_loop_failed_native_completion_records_the_wire_request(
    #[case] options: &str,
    #[case] limit: u32,
) {
    let record = failed_probe("openai/gpt-3.5-turbo-instruct", "completion", options).await;
    let body = object(&record, "raw_request_body");
    assert!(body.contains_key("prompt"));
    assert_eq!(body["max_tokens"], Json::Number(Number::from(limit)));
    assert!(!body.contains_key("extra_body"));
    if options.contains("operator") {
        assert!(object(&record, "raw_request_headers").contains_key("x-api-key"));
    }
}

#[rstest]
#[case::overridden(
    "gpt-4o-mini",
    "extra_body: {max_tokens: 3}, stream: false",
    "max_tokens",
    3
)]
#[case::reasoning("o3-mini", "", "max_completion_tokens", 7)]
#[case::scoped(
    "gpt-4o-mini",
    "extra_headers: {x-health-source: default}, provider_specific_header: [{custom_llm_provider: openai, extra_headers: {x-health-source: scoped, x-api-key: header-secret}}, {custom_llm_provider: azure, extra_headers: {x-health-source: other}}]",
    "max_tokens",
    7
)]
#[case::extension("gpt-4o-mini", "suffix: end", "max_tokens", 7)]
#[case::dropped(
    "gpt-4o-mini",
    "suffix: end, additional_drop_params: [suffix]",
    "max_tokens",
    7
)]
#[case::drop_body(
    "gpt-4o-mini",
    "additional_drop_params: [extra_body], extra_body: {min_tokens: 2}",
    "max_tokens",
    7
)]
#[tokio::test]
async fn background_loop_failed_bridge_records_the_wire_request(
    #[case] model: &str,
    #[case] options: &str,
    #[case] field: &str,
    #[case] limit: u32,
) {
    let record = failed_probe(&format!("openai/{model}"), "completion", options).await;
    let body = object(&record, "raw_request_body");
    assert!(body.contains_key("messages"));
    assert_eq!(body[field], Json::Number(Number::from(limit)));
    assert!(!body.contains_key("extra_body"));
    assert_eq!(body.contains_key("suffix"), options == "suffix: end");
    if options.contains("scoped") {
        let headers = object(&record, "raw_request_headers");
        assert_eq!(headers["x-health-source"], Json::Text("scoped".to_owned()));
    }
}

#[rstest]
#[case::normalized("normalize: true")]
#[case::empty("extra_body: {}")]
#[case::sentinel("encoding_format: NoNe")]
#[tokio::test]
async fn background_loop_failed_embedding_records_the_wire_request(#[case] options: &str) {
    let params = format!("{options}, {EXTRA_HEADERS}");
    let record = failed_probe("openai/text-embedding-3-small", "embedding", &params).await;
    let body = object(&record, "raw_request_body");
    assert!(body.contains_key("input"));
    assert!(!body.contains_key("extra_body"));
    if options == "normalize: true" {
        assert_eq!(body["normalize"], Json::Bool(true));
    }
    let headers = object(&record, "raw_request_headers");
    assert!(headers.contains_key("x-apikey"));
    assert_eq!(
        headers["x-health-source"],
        Json::Text("operator".to_owned())
    );
}

#[rstest]
#[case::default_encoding("text-embedding-3-small", "embedding", "", Some("base64"))]
#[case::override_encoding(
    "text-embedding-3-small",
    "embedding",
    "extra_body: {encoding_format: float}",
    Some("float")
)]
#[case::explicit_encoding(
    "text-embedding-3-small",
    "embedding",
    "encoding_format: float",
    Some("float")
)]
#[case::v1(
    "text-embedding-3-small",
    "embedding",
    "api_version: v1",
    Some("base64")
)]
#[case::token(
    "text-embedding-3-small",
    "embedding",
    "azure_ad_token: token-secret",
    Some("base64")
)]
#[case::key("gpt-4o-mini", "completion", "", None)]
#[case::drop_body(
    "gpt-4o-mini",
    "completion",
    "azure_ad_token: token-secret, additional_drop_params: [extra_body]",
    None
)]
#[case::live_token("gpt-4o-mini", "completion", LIVE_TOKEN, None)]
#[tokio::test]
async fn background_loop_failed_azure_records_the_wire_request(
    #[case] model: &str,
    #[case] mode: &str,
    #[case] options: &str,
    #[case] encoding: Option<&str>,
) {
    let record = failed_probe(&format!("azure/{model}"), mode, options).await;
    let body = object(&record, "raw_request_body");
    if let Some(format) = encoding {
        assert_eq!(body["encoding_format"], Json::Text(format.to_owned()));
    } else {
        assert!(body.contains_key("messages"));
    }
}
