use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_error::rate_limit::{ProxyRateLimitError, ProxyRateLimitErrorInit};

use super::support::{
    CREATE, Hooks, OPENAI_CONFIG, PreCallFake, Sdk, Setup, VERSION, assert_envelope, call, call_as,
    context, header, job, job_named, state, text,
};
use crate::api::fine_tuning_routes::ports::TuningError;
use crate::api::fine_tuning_routes::{JOBS_PATH, V1_JOBS_PATH};
use crate::pre_call::failure::PreCallFailure;

const REPLACEMENT: &[(&str, &str)] = &[
    ("model_id", "m9"),
    ("cache_key", "c9"),
    ("api_base", "https://replacement.test"),
];
const AUTH_MESSAGE: &str = "Authentication Error, No api key passed in.";

#[tokio::test]
async fn tuning_route_hooks_and_errors() {
    assert_replacement_drives_create().await;
    assert_replacement_drives_retrieve().await;
    assert_success_status_reads_the_hook_data().await;
    assert_hook_failure_uses_the_failure_hook().await;
    assert_sdk_failure_keeps_its_status().await;
    assert_pre_call_failures_are_reported().await;
    assert_pre_call_rate_limited_failure_is_reported().await;
    assert_list_never_calls_success().await;
    assert_routes_require_a_key().await;
    assert_success_is_json_with_region_header().await;
}

async fn assert_replacement_drives_create() {
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let hooks = Arc::new(Hooks::replacing(job_named("ft_replaced", REPLACEMENT)));
    let pre_call = Arc::new(PreCallFake::with_call_id("call-1"));
    let setup = Setup::new(sdk)
        .with_pre_call(pre_call)
        .with_hooks(Arc::clone(&hooks))
        .with_config(OPENAI_CONFIG);
    let reply = call(&state(setup), "POST", V1_JOBS_PATH, CREATE).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(text(&reply.body, "/id"), "ft_replaced");
    assert_eq!(header(&reply, "x-litellm-model-id"), "m9");
    assert_eq!(header(&reply, "x-litellm-cache-key"), "c9");
    assert_eq!(
        header(&reply, "x-litellm-model-api-base"),
        "https://replacement.test"
    );
    assert_eq!(header(&reply, "x-litellm-version"), VERSION);
    assert_eq!(hooks.successes()[0].job_id, "ft_a");
    assert_eq!(hooks.statuses(), vec![String::from("call-1")]);
}

async fn assert_replacement_drives_retrieve() {
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let hooks = Arc::new(Hooks::replacing(job_named("ft_replaced", REPLACEMENT)));
    let setup = Setup::new(sdk).with_hooks(hooks).with_config(OPENAI_CONFIG);
    let uri = format!("{V1_JOBS_PATH}/ft_a?custom_llm_provider=openai");
    let reply = call(&state(setup), "GET", &uri, "").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(text(&reply.body, "/id"), "ft_replaced");
    assert_eq!(header(&reply, "x-litellm-model-id"), "m9");
}

async fn assert_success_status_reads_the_hook_data() {
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let hooks = Arc::new(Hooks::writing_call_id("written"));
    let setup = Setup::new(sdk)
        .with_hooks(Arc::clone(&hooks))
        .with_config(OPENAI_CONFIG);
    let reply = call(&state(setup), "POST", V1_JOBS_PATH, CREATE).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(hooks.statuses(), vec![String::from("written")]);
}

async fn assert_hook_failure_uses_the_failure_hook() {
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let hooks = Arc::new(Hooks::failing(TuningError::Raised {
        class: "ValueError",
        message: String::from("the hook refused"),
        status: Some(418),
    }));
    let setup = Setup::new(Arc::clone(&sdk))
        .with_hooks(Arc::clone(&hooks))
        .with_config(OPENAI_CONFIG);
    let reply = call(&state(setup), "POST", V1_JOBS_PATH, CREATE).await;
    assert_envelope(
        &reply,
        StatusCode::IM_A_TEAPOT,
        "internal_server_error",
        "418",
    );
    assert_eq!(text(&reply.body, "/error/message"), "the hook refused");
    assert_eq!(hooks.successes().len(), 1);
    assert_eq!(hooks.failures().len(), 1);
    assert_eq!(
        hooks.failures()[0].error,
        "raised ValueError Some(418) the hook refused"
    );
    assert_eq!(sdk.create_calls().len(), 1);
}

async fn assert_sdk_failure_keeps_its_status() {
    let sdk = Arc::new(Sdk::failing(TuningError::Raised {
        class: "APIError",
        message: String::from("provider says no"),
        status: Some(404),
    }));
    let hooks = Arc::new(Hooks::default());
    let setup = Setup::new(sdk)
        .with_hooks(Arc::clone(&hooks))
        .with_config(OPENAI_CONFIG);
    let reply = call(&state(setup), "POST", V1_JOBS_PATH, CREATE).await;
    assert_envelope(
        &reply,
        StatusCode::NOT_FOUND,
        "internal_server_error",
        "404",
    );
    assert_eq!(text(&reply.body, "/error/message"), "provider says no");
    assert!(hooks.successes().is_empty());
    assert_eq!(
        hooks.failures()[0].error,
        "raised APIError Some(404) provider says no"
    );
}

async fn assert_pre_call_failures_are_reported() {
    let http = PreCallFailure::Http {
        status: 429,
        detail: JsonValue::String(String::from("slow down")),
    };
    assert_pre_call_failure(
        http,
        StatusCode::TOO_MANY_REQUESTS,
        "internal_server_error",
        "429",
        "slow down",
    )
    .await;
    let proxy = PreCallFailure::Proxy(Box::new(ProxyException::new(ProxyExceptionInit {
        message: String::from("the pre-call refused"),
        error_type: String::from("invalid_request_error"),
        param: Some(String::from("None")),
        code: ExceptionCode::Status(400),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })));
    let proxy_hooks = assert_pre_call_failure(
        proxy,
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        "400",
        "the pre-call refused",
    )
    .await;
    assert_eq!(
        proxy_hooks.failures()[0].error,
        "proxy the pre-call refused invalid_request_error null 400"
    );
}

async fn assert_pre_call_rate_limited_failure_is_reported() {
    let limited = ProxyRateLimitError::new(ProxyRateLimitErrorInit {
        detail: JsonValue::String(String::from("slow down")),
        headers: None,
        category: None,
        rate_limit_type: None,
        model: None,
        llm_provider: None,
    })
    .expect("a string detail needs no header");
    let limited_hooks = assert_pre_call_failure(
        PreCallFailure::RateLimited(Box::new(limited)),
        StatusCode::TOO_MANY_REQUESTS,
        "rate_limit_error",
        "429",
        "slow down",
    )
    .await;
    assert_eq!(
        limited_hooks.failures()[0].error,
        "proxy slow down rate_limit_error null 429"
    );
}

async fn assert_pre_call_failure(
    failure: PreCallFailure,
    status: StatusCode,
    kind: &str,
    code: &str,
    message: &str,
) -> Arc<Hooks> {
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let hooks = Arc::new(Hooks::default());
    let setup = Setup::new(Arc::clone(&sdk))
        .with_pre_call(Arc::new(PreCallFake::failing(failure)))
        .with_hooks(Arc::clone(&hooks))
        .with_config(OPENAI_CONFIG);
    let reply = call(&state(setup), "POST", V1_JOBS_PATH, CREATE).await;
    assert_envelope(&reply, status, kind, code);
    assert_eq!(text(&reply.body, "/error/message"), message);
    assert!(sdk.create_calls().is_empty());
    assert!(hooks.successes().is_empty());
    assert_eq!(hooks.failures().len(), 1);
    hooks
}

async fn assert_list_never_calls_success() {
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let hooks = Arc::new(Hooks::default());
    let setup = Setup::new(sdk)
        .with_hooks(Arc::clone(&hooks))
        .with_config(OPENAI_CONFIG);
    let uri = format!("{V1_JOBS_PATH}?custom_llm_provider=openai");
    let reply = call(&state(setup), "GET", &uri, "").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(hooks.successes().is_empty());
    assert!(hooks.statuses().is_empty());
}

async fn assert_routes_require_a_key() {
    let routes = [
        ("POST", String::from(V1_JOBS_PATH)),
        ("POST", String::from(JOBS_PATH)),
        ("GET", format!("{V1_JOBS_PATH}/ft_a")),
        ("GET", format!("{JOBS_PATH}/ft_a")),
        ("GET", String::from(V1_JOBS_PATH)),
        ("GET", String::from(JOBS_PATH)),
    ];
    for (method, uri) in routes {
        let sdk = Arc::new(Sdk::replying(job("ft_a")));
        let pre_call = Arc::new(PreCallFake::default());
        let setup = Setup::new(Arc::clone(&sdk)).with_pre_call(Arc::clone(&pre_call));
        let reply = call_as(&state(setup), method, &uri, "", None).await;
        assert_envelope(
            &reply,
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "401",
        );
        assert_eq!(text(&reply.body, "/error/message"), AUTH_MESSAGE);
        assert!(pre_call.calls().is_empty());
        assert!(sdk.create_calls().is_empty());
        assert!(sdk.retrieve_calls().is_empty());
        assert!(sdk.list_calls().is_empty());
    }
}

async fn assert_success_is_json_with_region_header() {
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let setup = Setup::new(sdk).with_config(OPENAI_CONFIG);
    let owner = context(r#"{"api_key":"sk-test","allowed_model_region":"eu"}"#);
    let reply = call_as(&state(setup), "POST", V1_JOBS_PATH, CREATE, Some(&owner)).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(header(&reply, "content-type").starts_with("application/json"));
    assert_eq!(header(&reply, "x-litellm-model-id"), "m1");
    assert_eq!(header(&reply, "x-litellm-version"), VERSION);
    assert_eq!(header(&reply, "x-litellm-model-region"), "eu");
}
