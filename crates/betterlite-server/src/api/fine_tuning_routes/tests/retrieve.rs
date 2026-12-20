use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::json;

use super::support::{
    BOTH_CONFIGS, Checker, Executor, Hooks, INVALID_REQUEST, OPENAI_CONFIG, OWNERSHIP_UNAVAILABLE,
    PreCallFake, RAW_JOB, ROUTER_MISSING_DETAIL, Reply, Sdk, Setup, assert_envelope,
    assert_job_reply, assert_litellm_headers, call, job, state, text, unified,
};
use crate::api::fine_tuning_routes::{JOBS_PATH, V1_JOBS_PATH};

const V1_JOB: &str = "/v1/fine_tuning/jobs/ft_a";
const PLAIN_JOB: &str = "/fine_tuning/jobs/ft_a";
const AZURE_BODY: &str = r#"{"custom_llm_provider":"azure"}"#;
const UNSET_CONFIG: &str = "fine_tuning_config is not set, set it on your config.yaml file.";
type ProviderCase = (
    &'static str,
    &'static str,
    &'static str,
    Option<&'static str>,
    &'static str,
    &'static str,
    &'static str,
);
const PROVIDER_CASES: [ProviderCase; 6] = [
    (
        V1_JOB,
        "custom_llm_provider=openai",
        AZURE_BODY,
        Some(BOTH_CONFIGS),
        "azure",
        "https://azure.mock",
        "sk-az",
    ),
    (
        PLAIN_JOB,
        "custom_llm_provider=openai",
        AZURE_BODY,
        Some(BOTH_CONFIGS),
        "azure",
        "https://azure.mock",
        "sk-az",
    ),
    (
        V1_JOB,
        "custom_llm_provider=openai",
        r#"{"custom_llm_provider":""}"#,
        Some(BOTH_CONFIGS),
        "openai",
        "https://openai.mock",
        "sk-oa",
    ),
    (
        V1_JOB,
        "custom_llm_provider=openai",
        r#"{"custom_llm_provider":null}"#,
        Some(BOTH_CONFIGS),
        "openai",
        "https://openai.mock",
        "sk-oa",
    ),
    (
        V1_JOB,
        "custom_llm_provider=openai",
        "{bad",
        Some(OPENAI_CONFIG),
        "openai",
        "https://openai.mock",
        "sk-oa",
    ),
    (
        V1_JOB,
        "custom_llm_provider=openai",
        "",
        Some(OPENAI_CONFIG),
        "openai",
        "https://openai.mock",
        "sk-oa",
    ),
];

#[tokio::test]
async fn retrieve_provider_body_over_query() {
    assert_body_provider_selection().await;
    assert_non_object_body_fails_get().await;
    assert_query_validation_runs_before_handler().await;
    assert_body_name_is_unconstrained().await;
    assert_no_provider_is_400().await;
    assert_path_id_is_authoritative().await;
    assert_empty_config_uses_openai_default().await;
    assert_unset_config_is_500().await;
}

#[tokio::test]
async fn retrieve_managed_job() {
    assert_raw_job_checked_before_pre_call().await;
    assert_unified_without_checker_is_500().await;
    assert_unified_without_router_is_500().await;
    assert_resolved_job_keeps_public_id().await;
    assert_slash_ids_are_captured_whole().await;
}

#[tokio::test]
async fn retrieve_resolved_none_reports_the_hidden_params_attribute_error() {
    let target = format!("{V1_JOBS_PATH}/{}", unified("litellm_proxy:model:job:abc"));
    let executor = Arc::new(Executor::returning_none());
    let setup = Setup::new(Arc::new(Sdk::returning_none())).with_executor(executor);
    let reply = call(&state(setup), "GET", &target, "").await;
    assert_envelope(
        &reply,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        "500",
    );
    assert_eq!(
        text(&reply.body, "/error/message"),
        "'NoneType' object has no attribute '_hidden_params'"
    );
}

async fn retrieve(
    uri: &str,
    query: &str,
    body: &str,
    config: Option<&str>,
) -> (Reply, Arc<Sdk>, Arc<PreCallFake>) {
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let pre_call = Arc::new(PreCallFake::with_call_id("call-1"));
    let setup = Setup::new(Arc::clone(&sdk))
        .with_pre_call(Arc::clone(&pre_call))
        .with_optional_config(config);
    let url = format!("{uri}?{query}");
    let reply = call(&state(setup), "GET", &url, body).await;
    (reply, sdk, pre_call)
}

async fn assert_body_provider_selection() {
    for case in PROVIDER_CASES {
        assert_provider_case(case).await;
    }
}

async fn assert_provider_case(case: ProviderCase) {
    let (uri, query, body, config, provider, api_base, api_key) = case;
    let (reply, sdk, _) = retrieve(uri, query, body, config).await;
    assert_job_reply(&reply, "ft_a");
    assert_litellm_headers(&reply);
    let record = &sdk.retrieve_calls()[0];
    assert_eq!(record.job_id, "ft_a");
    assert_eq!(record.provider.as_deref(), Some(provider));
    assert_eq!(record.api_base.as_deref(), Some(api_base));
    assert_eq!(record.api_key.as_deref(), Some(api_key));
}

async fn assert_non_object_body_fails_get() {
    for (body, kind) in [("[]", "list"), ("null", "NoneType"), ("3", "int")] {
        let (reply, sdk, _) = retrieve(
            V1_JOB,
            "custom_llm_provider=openai",
            body,
            Some(OPENAI_CONFIG),
        )
        .await;
        assert_envelope(
            &reply,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_server_error",
            "500",
        );
        assert_eq!(
            text(&reply.body, "/error/message"),
            format!("'{kind}' object has no attribute 'get'")
        );
        assert!(sdk.retrieve_calls().is_empty());
    }
}

async fn assert_query_validation_runs_before_handler() {
    let (reply, sdk, pre_call) =
        retrieve(V1_JOB, "custom_llm_provider=bad", "", Some(OPENAI_CONFIG)).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(text(&reply.body, "/detail/0/type"), "literal_error");
    assert!(pre_call.calls().is_empty());
    assert!(sdk.retrieve_calls().is_empty());
}

async fn assert_body_name_is_unconstrained() {
    let config = r#"[{"custom_llm_provider":"vertex_ai","api_base":"https://vertex.mock"}]"#;
    let body = r#"{"custom_llm_provider":"vertex_ai"}"#;
    let (reply, sdk, _) = retrieve(V1_JOB, "", body, Some(config)).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        sdk.retrieve_calls()[0].provider.as_deref(),
        Some("vertex_ai")
    );
    assert_eq!(
        sdk.retrieve_calls()[0].api_base.as_deref(),
        Some("https://vertex.mock")
    );
}

async fn assert_no_provider_is_400() {
    let (reply, sdk, _) = retrieve(V1_JOB, "", "{}", Some(OPENAI_CONFIG)).await;
    assert_envelope(
        &reply,
        StatusCode::BAD_REQUEST,
        "internal_server_error",
        "400",
    );
    assert_eq!(text(&reply.body, "/error/message"), INVALID_REQUEST);
    assert!(sdk.retrieve_calls().is_empty());
}

async fn assert_path_id_is_authoritative() {
    let decoded = "litellm_proxy:model:job:abc";
    let target = format!("{V1_JOBS_PATH}/{}", unified(decoded));
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let executor = Arc::new(Executor::replying(job("ft_public")));
    let setup = Setup::new(Arc::clone(&sdk))
        .with_executor(Arc::clone(&executor))
        .with_config(BOTH_CONFIGS);
    let reply = call(
        &state(setup),
        "GET",
        &format!("{target}?custom_llm_provider=openai"),
        AZURE_BODY,
    )
    .await;
    assert_job_reply(&reply, "ft_public");
    assert_eq!(executor.calls()[0].unified_id.as_deref(), Some(decoded));
    assert!(sdk.retrieve_calls().is_empty());
}

async fn assert_empty_config_uses_openai_default() {
    let (reply, sdk, _) = retrieve(V1_JOB, "custom_llm_provider=openai", "", Some("[]")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(sdk.retrieve_calls()[0].provider.as_deref(), Some("openai"));
}

async fn assert_unset_config_is_500() {
    let (reply, sdk, _) = retrieve(V1_JOB, "custom_llm_provider=openai", "", None).await;
    assert_envelope(
        &reply,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        "500",
    );
    assert_eq!(text(&reply.body, "/error/message"), UNSET_CONFIG);
    assert!(sdk.retrieve_calls().is_empty());
}

async fn assert_raw_job_checked_before_pre_call() {
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let pre_call = Arc::new(PreCallFake::default());
    let setup = Setup::new(Arc::clone(&sdk))
        .with_pre_call(Arc::clone(&pre_call))
        .with_checker(Arc::new(Checker { allow: true }), true)
        .with_config(OPENAI_CONFIG);
    let reply = call(
        &state(setup),
        "GET",
        &format!("{V1_JOB}?custom_llm_provider=openai"),
        "",
    )
    .await;
    assert_envelope(
        &reply,
        StatusCode::BAD_REQUEST,
        "internal_server_error",
        "400",
    );
    assert_eq!(text(&reply.body, "/error/message"), RAW_JOB);
    assert!(pre_call.calls().is_empty());
    assert!(sdk.retrieve_calls().is_empty());
}

async fn assert_unified_without_checker_is_500() {
    let target = format!("{V1_JOBS_PATH}/{}", unified("litellm_proxy:model:job:abc"));
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let pre_call = Arc::new(PreCallFake::default());
    let setup = Setup::new(sdk)
        .with_pre_call(Arc::clone(&pre_call))
        .requiring_managed_files();
    let reply = call(&state(setup), "GET", &target, "").await;
    assert_envelope(
        &reply,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        "500",
    );
    assert_eq!(text(&reply.body, "/error/message"), OWNERSHIP_UNAVAILABLE);
    assert!(pre_call.calls().is_empty());
}

async fn assert_unified_without_router_is_500() {
    let target = format!("{V1_JOBS_PATH}/{}", unified("litellm_proxy:model:job:abc"));
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let reply = call(&state(Setup::new(sdk)), "GET", &target, "").await;
    assert_envelope(
        &reply,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        "500",
    );
    assert_eq!(text(&reply.body, "/error/message"), ROUTER_MISSING_DETAIL);
}

async fn assert_resolved_job_keeps_public_id() {
    let decoded = "litellm_proxy:model:job:abc";
    let target = format!("{V1_JOBS_PATH}/{}", unified(decoded));
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let executor = Arc::new(Executor::replying(job("ft_public")));
    let hooks = Arc::new(Hooks::default());
    let setup = Setup::new(Arc::clone(&sdk))
        .with_hooks(Arc::clone(&hooks))
        .with_executor(Arc::clone(&executor));
    let reply = call(&state(setup), "GET", &target, "").await;
    assert_job_reply(&reply, "ft_public");
    assert_litellm_headers(&reply);
    assert_eq!(executor.calls()[0].unified_id.as_deref(), Some(decoded));
    assert!(sdk.retrieve_calls().is_empty());
    let hidden = &hooks.successes()[0].hidden;
    assert_eq!(
        hidden.get("unified_finetuning_job_id").cloned(),
        Some(json!(decoded))
    );
}

async fn assert_slash_ids_are_captured_whole() {
    for uri in [V1_JOBS_PATH, JOBS_PATH] {
        let (reply, sdk, _) = retrieve(
            &format!("{uri}/a/b"),
            "custom_llm_provider=openai",
            "",
            Some(OPENAI_CONFIG),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(sdk.retrieve_calls()[0].job_id, "a/b");
    }
}
