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

#[tokio::test]
async fn retrieve_provider_body_over_query() {
    assert_body_over_query_aliases().await;
    assert_falsy_body_falls_back_to_query().await;
    assert_invalid_body_is_ignored().await;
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

async fn retrieve(
    uri: &str,
    query: &str,
    body: &str,
    config: Option<&str>,
) -> (Reply, Arc<Sdk>, Arc<PreCallFake>) {
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let pre_call = Arc::new(PreCallFake::with_call_id("call-1"));
    let setup = Setup::new(sdk.clone())
        .with_pre_call(pre_call.clone())
        .with_optional_config(config);
    let url = format!("{uri}?{query}");
    let reply = call(&state(setup), "GET", &url, body).await;
    (reply, sdk, pre_call)
}

async fn assert_body_over_query_aliases() {
    for uri in [V1_JOB, PLAIN_JOB] {
        let (reply, sdk, _) = retrieve(
            uri,
            "custom_llm_provider=openai",
            AZURE_BODY,
            Some(BOTH_CONFIGS),
        )
        .await;
        assert_job_reply(&reply, "ft_a");
        assert_litellm_headers(&reply);
        let records = sdk.retrieve_calls();
        assert_eq!(records[0].job_id, "ft_a");
        assert_eq!(records[0].provider.as_deref(), Some("azure"));
        assert_eq!(records[0].api_base.as_deref(), Some("https://azure.mock"));
        assert_eq!(records[0].api_key.as_deref(), Some("sk-az"));
    }
}

async fn assert_falsy_body_falls_back_to_query() {
    for body in [
        r#"{"custom_llm_provider":""}"#,
        r#"{"custom_llm_provider":null}"#,
    ] {
        let (reply, sdk, _) = retrieve(
            V1_JOB,
            "custom_llm_provider=openai",
            body,
            Some(BOTH_CONFIGS),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(sdk.retrieve_calls()[0].provider.as_deref(), Some("openai"));
        assert_eq!(
            sdk.retrieve_calls()[0].api_base.as_deref(),
            Some("https://openai.mock")
        );
    }
}

async fn assert_invalid_body_is_ignored() {
    for body in ["{bad", ""] {
        let (reply, sdk, _) = retrieve(
            V1_JOB,
            "custom_llm_provider=openai",
            body,
            Some(OPENAI_CONFIG),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(sdk.retrieve_calls()[0].provider.as_deref(), Some("openai"));
    }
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
    let setup = Setup::new(sdk.clone())
        .with_executor(executor.clone())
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
    let setup = Setup::new(sdk.clone())
        .with_pre_call(pre_call.clone())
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
        .with_pre_call(pre_call.clone())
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
    let setup = Setup::new(sdk.clone())
        .with_hooks(hooks.clone())
        .with_executor(executor.clone());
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
