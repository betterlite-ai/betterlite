use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_auth::auth_identity::records::SourceKey;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimitError;
use betterlite_core::api::request_body::RequestBodyError;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_error::rate_limit::{ProxyRateLimitError, ProxyRateLimitErrorInit};
use rstest::rstest;
use secrecy::ExposeSecret as _;

use super::support::{
    Hooks, PreCallFake, Sdk, Setup, VERSION, call, call_with, caller, header, job, json_map,
    null_at, state, text,
};
use crate::api::fine_tuning_cancel::ports::{CancelError, cancel_call};
use crate::mcp::oauth_routes::body_failure;
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::route_type::RouteType;

const RAW_ID: &str = "ft_a";
const AZURE_CONFIG: &str = r#"[{"custom_llm_provider":"azure","api_base":"https://azure.mock","api_key":"sk-az","api_version":"2024-08-01-preview"}]"#;

fn cancelled() -> Arc<Sdk> {
    Arc::new(Sdk::replying(job(RAW_ID, &[])))
}

#[rstest]
#[case::without_v1("/fine_tuning/jobs/ft_a/cancel")]
#[case::with_v1("/v1/fine_tuning/jobs/ft_a/cancel")]
#[tokio::test]
async fn both_aliases_cancel_and_default_to_openai(#[case] uri: &str) {
    let sdk = cancelled();
    let fixture = state(Setup::new(Arc::clone(&sdk)));
    let reply = call(&fixture, uri, "{}", &caller()).await;
    assert_eq!(reply.status, StatusCode::OK, "{uri}");
    assert_eq!(text(&reply.body, "/id"), RAW_ID, "{uri}");
    assert_eq!(text(&reply.body, "/status"), "cancelled", "{uri}");
    assert_eq!(header(&reply, "content-type"), "application/json", "{uri}");
    let calls = sdk.calls();
    assert_eq!(calls.len(), 1, "{uri}");
    assert_eq!(calls[0].job_id, RAW_ID, "{uri}");
    assert_eq!(calls[0].provider.as_deref(), Some("openai"), "{uri}");
    assert!(calls[0].async_flag, "{uri}");
}

#[tokio::test]
async fn azure_config_overlays_the_call() {
    let sdk = cancelled();
    let setup = Setup::new(Arc::clone(&sdk)).with_config(AZURE_CONFIG);
    let fixture = state(setup);
    let reply = call(
        &fixture,
        "/v1/fine_tuning/jobs/ft_a/cancel",
        r#"{"custom_llm_provider":"azure"}"#,
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let calls = sdk.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].provider.as_deref(), Some("azure"));
    assert_eq!(calls[0].api_base.as_deref(), Some("https://azure.mock"));
    assert_eq!(calls[0].api_key.as_deref(), Some("sk-az"));
    assert_eq!(calls[0].api_version.as_deref(), Some("2024-08-01-preview"));
}

#[rstest]
#[case::raw_slashes("/v1/fine_tuning/jobs/a/b/cancel", "a/b")]
#[case::encoded_slash("/v1/fine_tuning/jobs/a%2Fb/cancel", "a/b")]
#[tokio::test]
async fn path_id_with_a_slash_is_captured_whole(#[case] uri: &str, #[case] expected: &str) {
    let sdk = Arc::new(Sdk::replying(job(expected, &[])));
    let fixture = state(Setup::new(Arc::clone(&sdk)));
    let reply = call(&fixture, uri, "{}", &caller()).await;
    assert_eq!(reply.status, StatusCode::OK, "{uri}");
    assert_eq!(sdk.calls()[0].job_id, expected, "{uri}");
}

#[tokio::test]
async fn query_provider_is_ignored() {
    let sdk = cancelled();
    let fixture = state(Setup::new(Arc::clone(&sdk)).with_config(AZURE_CONFIG));
    let reply = call(
        &fixture,
        "/v1/fine_tuning/jobs/ft_a/cancel?custom_llm_provider=azure",
        "{}",
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let calls = sdk.calls();
    assert_eq!(calls[0].provider.as_deref(), Some("openai"));
    assert_eq!(calls[0].api_base, None);
}

#[tokio::test]
async fn body_job_id_cannot_overwrite_the_path_id() {
    let sdk = cancelled();
    let fixture = state(Setup::new(Arc::clone(&sdk)));
    let reply = call(
        &fixture,
        "/v1/fine_tuning/jobs/ft_a/cancel",
        r#"{"fine_tuning_job_id":"ft_body"}"#,
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(sdk.calls()[0].job_id, "ft_a");
}

#[rstest]
#[case::empty("")]
#[case::malformed(r#"{"custom_llm_provider":"#)]
#[case::truncated(r#"{"custom_llm_provider"#)]
#[tokio::test]
async fn malformed_and_empty_bodies_take_the_openai_default(#[case] body: &str) {
    let sdk = cancelled();
    let fixture = state(Setup::new(Arc::clone(&sdk)));
    let reply = call(
        &fixture,
        "/v1/fine_tuning/jobs/ft_a/cancel",
        body,
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{body}");
    assert_eq!(sdk.calls()[0].provider.as_deref(), Some("openai"), "{body}");
}

#[rstest]
#[case::list("[]", "list")]
#[case::null("null", "NoneType")]
#[case::integer("3", "int")]
#[case::float("1.5", "float")]
#[case::text(r#""x""#, "str")]
#[case::boolean("true", "bool")]
#[tokio::test]
async fn non_object_bodies_fail_at_get(#[case] body: &str, #[case] kind: &str) {
    let sdk = cancelled();
    let hooks = Arc::new(Hooks::default());
    let fixture = state(Setup::new(Arc::clone(&sdk)).with_hooks(Arc::clone(&hooks)));
    let reply = call(
        &fixture,
        "/v1/fine_tuning/jobs/ft_a/cancel",
        body,
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(
        text(&reply.body, "/error/message"),
        format!("'{kind}' object has no attribute 'get'"),
        "{body}"
    );
    assert_eq!(text(&reply.body, "/error/type"), "internal_server_error");
    null_at(&reply, "/error/param");
    assert_eq!(text(&reply.body, "/error/code"), "500");
    assert!(sdk.calls().is_empty());
    let failures = hooks.failures();
    assert_eq!(failures.len(), 1, "{body}");
    assert_eq!(
        failures[0].data,
        json_map(r#"{"fine_tuning_job_id":"ft_a"}"#)
    );
}

#[rstest]
#[case::unset_with_selector(r#"{"custom_llm_provider":"azure"}"#)]
#[case::unset_with_empty_body("{}")]
#[case::unset_with_malformed_body("{")]
#[tokio::test]
async fn unset_finetune_settings_raise(#[case] body: &str) {
    let sdk = cancelled();
    let hooks = Arc::new(Hooks::default());
    let fixture = state(
        Setup::new(Arc::clone(&sdk))
            .with_hooks(Arc::clone(&hooks))
            .without_config(),
    );
    let reply = call(
        &fixture,
        "/v1/fine_tuning/jobs/ft_a/cancel",
        body,
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(
        text(&reply.body, "/error/message"),
        "fine_tuning_config is not set, set it on your config.yaml file."
    );
    assert_eq!(text(&reply.body, "/error/type"), "internal_server_error");
    null_at(&reply, "/error/param");
    assert_eq!(text(&reply.body, "/error/code"), "500");
    assert!(sdk.calls().is_empty());
    assert_eq!(hooks.failures().len(), 1);
}

#[tokio::test]
async fn unmatched_provider_falls_through_to_openai() {
    let sdk = cancelled();
    let fixture = state(Setup::new(Arc::clone(&sdk)).with_config(AZURE_CONFIG));
    let reply = call(
        &fixture,
        "/v1/fine_tuning/jobs/ft_a/cancel",
        r#"{"custom_llm_provider":"openai"}"#,
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let calls = sdk.calls();
    assert_eq!(calls[0].provider.as_deref(), Some("openai"));
    assert_eq!(calls[0].api_base, None);
    assert_eq!(calls[0].api_key, None);
}

#[tokio::test]
async fn a_config_entry_without_a_provider_never_matches() {
    let sdk = cancelled();
    let fixture =
        state(Setup::new(Arc::clone(&sdk)).with_config(r#"[{"api_base":"https://null.mock"}]"#));
    let reply = call(
        &fixture,
        "/v1/fine_tuning/jobs/ft_a/cancel",
        "{}",
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let calls = sdk.calls();
    assert_eq!(calls[0].provider.as_deref(), Some("openai"));
    assert_eq!(calls[0].api_base, None);
}

#[tokio::test]
async fn null_sdk_response_is_invalid_request() {
    let sdk = Arc::new(Sdk::returning_none());
    let fixture = state(Setup::new(Arc::clone(&sdk)));
    let reply = call(
        &fixture,
        "/v1/fine_tuning/jobs/ft_a/cancel",
        "{}",
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        text(&reply.body, "/error/message"),
        "Invalid request, No litellm managed file id or custom_llm_provider provided."
    );
    assert_eq!(text(&reply.body, "/error/type"), "internal_server_error");
    null_at(&reply, "/error/param");
    assert_eq!(text(&reply.body, "/error/code"), "400");
}

#[rstest]
#[case::not_found(
    "NotFoundError",
    404_u16,
    "litellm.NotFoundError: OpenAIException - The job ft_a does not exist"
)]
#[case::rate_limit(
    "RateLimitError",
    429_u16,
    "litellm.RateLimitError: OpenAIException - Rate limit reached"
)]
#[tokio::test]
async fn sdk_failures_keep_their_status(
    #[case] class: &'static str,
    #[case] status: u16,
    #[case] message: &'static str,
) {
    let sdk = Arc::new(Sdk::failing(CancelError::Raised {
        class,
        message: String::from(message),
        status: Some(status),
    }));
    let hooks = Arc::new(Hooks::default());
    let fixture = state(Setup::new(Arc::clone(&sdk)).with_hooks(Arc::clone(&hooks)));
    let reply = call(
        &fixture,
        "/v1/fine_tuning/jobs/ft_a/cancel",
        "{}",
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::from_u16(status).unwrap());
    assert_eq!(text(&reply.body, "/error/message"), message);
    assert_eq!(text(&reply.body, "/error/type"), "internal_server_error");
    null_at(&reply, "/error/param");
    assert_eq!(text(&reply.body, "/error/code"), status.to_string());
    let failures = hooks.failures();
    assert_eq!(failures.len(), 1);
    assert!(
        failures[0].error.starts_with("raised "),
        "{}",
        failures[0].error
    );
}

#[tokio::test]
async fn pre_call_proxy_failure_maps_through_the_converter() {
    let sdk = cancelled();
    let pre_call = Arc::new(PreCallFake::failing(PreCallFailure::Proxy(Box::new(
        ProxyException::new(ProxyExceptionInit {
            message: String::from("budget exceeded"),
            error_type: String::from("budget_exceeded"),
            param: None,
            code: ExceptionCode::Status(429),
            headers: BTreeMap::new(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        }),
    ))));
    let hooks = Arc::new(Hooks::default());
    let fixture = state(
        Setup::new(Arc::clone(&sdk))
            .with_pre_call(Arc::clone(&pre_call))
            .with_hooks(Arc::clone(&hooks)),
    );
    let reply = call(
        &fixture,
        "/v1/fine_tuning/jobs/ft_a/cancel",
        "{}",
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(text(&reply.body, "/error/message"), "budget exceeded");
    assert_eq!(text(&reply.body, "/error/type"), "budget_exceeded");
    null_at(&reply, "/error/param");
    assert_eq!(text(&reply.body, "/error/code"), "429");
    assert!(sdk.calls().is_empty());
    assert_eq!(hooks.failures().len(), 1);
    let calls = pre_call.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].data, json_map(r#"{"fine_tuning_job_id":"ft_a"}"#));
    assert_eq!(calls[0].route_type, RouteType::CancelFineTuningJob);
    assert_eq!(calls[0].version.as_deref(), Some(VERSION));
    assert!(calls[0].model.is_none());
    assert!(!calls[0].skip_guardrails);
}

#[tokio::test]
async fn pre_call_rate_limited_failure_becomes_the_429_envelope() {
    let sdk = cancelled();
    let limited = ProxyRateLimitError::new(ProxyRateLimitErrorInit {
        detail: JsonValue::String(String::from("slow down")),
        headers: None,
        category: None,
        rate_limit_type: None,
        model: None,
        llm_provider: None,
    })
    .expect("a string detail needs no header");
    let pre_call = Arc::new(PreCallFake::failing(PreCallFailure::RateLimited(Box::new(
        limited,
    ))));
    let hooks = Arc::new(Hooks::default());
    let fixture = state(
        Setup::new(Arc::clone(&sdk))
            .with_pre_call(Arc::clone(&pre_call))
            .with_hooks(Arc::clone(&hooks)),
    );
    let reply = call(
        &fixture,
        "/v1/fine_tuning/jobs/ft_a/cancel",
        "{}",
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(text(&reply.body, "/error/message"), "slow down");
    assert_eq!(text(&reply.body, "/error/type"), "rate_limit_error");
    null_at(&reply, "/error/param");
    assert_eq!(text(&reply.body, "/error/code"), "429");
    assert!(sdk.calls().is_empty());
    assert_eq!(hooks.failures().len(), 1);
}

#[tokio::test]
async fn pre_call_http_failure_becomes_internal_server_error() {
    let sdk = cancelled();
    let pre_call = Arc::new(PreCallFake::failing(PreCallFailure::Http {
        status: 400,
        detail: JsonValue::String(String::from("the request needs a model")),
    }));
    let fixture = state(Setup::new(Arc::clone(&sdk)).with_pre_call(pre_call));
    let reply = call(
        &fixture,
        "/v1/fine_tuning/jobs/ft_a/cancel",
        "{}",
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        text(&reply.body, "/error/message"),
        "the request needs a model"
    );
    assert_eq!(text(&reply.body, "/error/type"), "internal_server_error");
    null_at(&reply, "/error/param");
    assert_eq!(text(&reply.body, "/error/code"), "400");
    assert!(sdk.calls().is_empty());
}

#[rstest]
#[case::missing_suffix("/v1/fine_tuning/jobs/ft_a")]
#[case::other_suffix("/v1/fine_tuning/jobs/ft_a/cancel/extra")]
#[case::suffix_only("/v1/fine_tuning/jobs/cancel")]
#[tokio::test]
async fn the_cancel_suffix_is_required(#[case] uri: &str) {
    let sdk = cancelled();
    let fixture = state(Setup::new(Arc::clone(&sdk)));
    let reply = call(&fixture, uri, "{}", &caller()).await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED, "{uri}");
    assert_eq!(text(&reply.body, "/detail"), "Method Not Allowed");
    assert!(sdk.calls().is_empty());
}

#[rstest]
#[case::without_v1("/fine_tuning/jobs/ft_a/cancel")]
#[case::with_v1("/v1/fine_tuning/jobs/ft_a/cancel")]
#[tokio::test]
async fn missing_auth_is_401_before_the_hooks(#[case] uri: &str) {
    let sdk = cancelled();
    let hooks = Arc::new(Hooks::default());
    let fixture = state(Setup::new(Arc::clone(&sdk)).with_hooks(Arc::clone(&hooks)));
    let reply = call_with(&fixture, uri, "{}", None, &[]).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{uri}");
    assert_eq!(text(&reply.body, "/error/type"), "authentication_error");
    null_at(&reply, "/error/param");
    assert_eq!(text(&reply.body, "/error/code"), "401");
    assert!(hooks.successes().is_empty(), "{uri}");
    assert!(hooks.failures().is_empty(), "{uri}");
    assert!(hooks.statuses().is_empty(), "{uri}");
    assert!(sdk.calls().is_empty(), "{uri}");
}

#[tokio::test]
async fn an_identity_without_a_key_is_401_before_the_hooks() {
    let sdk = cancelled();
    let hooks = Arc::new(Hooks::default());
    let fixture = state(Setup::new(Arc::clone(&sdk)).with_hooks(Arc::clone(&hooks)));
    let mut identity = caller();
    identity.principal.source_key = SourceKey(None);
    let reply = call(
        &fixture,
        "/v1/fine_tuning/jobs/ft_a/cancel",
        "{}",
        &identity,
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(text(&reply.body, "/error/type"), "authentication_error");
    null_at(&reply, "/error/param");
    assert_eq!(text(&reply.body, "/error/code"), "401");
    assert!(hooks.successes().is_empty());
    assert!(hooks.failures().is_empty());
    assert!(hooks.statuses().is_empty());
    assert!(sdk.calls().is_empty());
}

#[tokio::test]
async fn a_body_reader_limit_keeps_its_own_envelope() {
    let error = RequestBodyError::Limit(ApiLimitError::JsonTooLarge {
        observed: 9_usize,
        limit: 8_usize,
    });
    let response = body_failure(&error);
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads");
    let body: JsonValue = serde_json::from_slice(&bytes).expect("the envelope is JSON");
    assert_eq!(
        text(&body, "/error/message"),
        "the request JSON body is 9 bytes; the maximum is 8"
    );
    assert_eq!(text(&body, "/error/type"), "invalid_request_error");
    assert_eq!(text(&body, "/error/param"), "body");
    assert_eq!(text(&body, "/error/code"), "request_too_large");
}

#[tokio::test]
async fn a_python_none_param_name_is_dropped() {
    let sdk = cancelled();
    let pre_call = Arc::new(PreCallFake::failing(PreCallFailure::Proxy(Box::new(
        ProxyException::new(ProxyExceptionInit {
            message: String::from("budget exceeded"),
            error_type: String::from("budget_exceeded"),
            param: Some(String::from("None")),
            code: ExceptionCode::Status(429),
            headers: BTreeMap::new(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        }),
    ))));
    let fixture = state(Setup::new(Arc::clone(&sdk)).with_pre_call(pre_call));
    let reply = call(
        &fixture,
        "/v1/fine_tuning/jobs/ft_a/cancel",
        "{}",
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(text(&reply.body, "/error/message"), "budget exceeded");
    null_at(&reply, "/error/param");
    assert!(sdk.calls().is_empty());
}

#[test]
fn cancel_call_splits_request_params_and_extra_fields() {
    let data = json_map(
        r#"{"fine_tuning_job_id":"ft_a","custom_llm_provider":"azure","api_base":"https://azure.mock","api_key":"sk-az","api_version":"2024-08-01-preview","organization":"org-1","request_timeout":9.5,"max_retries":2,"azure_ad_token":"ad-1","extra_headers":{"x-a":"1"},"extra_body":{"y":"2"}}"#,
    );
    let Ok(call) = cancel_call(&data) else {
        panic!("expected a built cancel call");
    };
    assert_eq!(call.fine_tuning_job_id, "ft_a");
    assert_eq!(call.custom_llm_provider.as_deref(), Some("azure"));
    assert_eq!(call.params.api_base.as_deref(), Some("https://azure.mock"));
    assert_eq!(
        call.params
            .api_key
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
        Some(String::from("sk-az"))
    );
    assert_eq!(
        call.params.api_version.as_deref(),
        Some("2024-08-01-preview")
    );
    assert_eq!(call.params.organization.as_deref(), Some("org-1"));
    assert_eq!(call.params.request_timeout, Some(9.5_f64));
    assert_eq!(call.params.max_retries, Some(2_i64));
    assert_eq!(
        call.params
            .azure_ad_token
            .as_ref()
            .map(|token| token.expose_secret().to_owned()),
        Some(String::from("ad-1"))
    );
    let headers = call.extra_headers.expect("extra_headers decodes");
    assert_eq!(headers.get("x-a").map(String::as_str), Some("1"));
    let body = call.extra_body.expect("extra_body decodes");
    assert_eq!(body.get("y").map(String::as_str), Some("2"));
}
