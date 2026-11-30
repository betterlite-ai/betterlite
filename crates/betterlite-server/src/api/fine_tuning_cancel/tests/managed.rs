use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;

use super::support::{
    Checker, Executor, Hooks, Sdk, Setup, call, caller, job, json_map, null_at, state, text,
    unified,
};
use crate::api::fine_tuning_cancel::ports::CancelError;

const RAW_ID: &str = "ft_a";
const UNIFIED: &str = "litellm_proxy:finetuning_job;unified_id,u1;llm_target_model,gpt";
const RAW_DETAIL: &str = "Raw provider fine-tuning job ids cannot be used when require_managed_files is enabled in litellm_settings. Use the LiteLLM managed fine-tuning job id returned when the fine-tuning job was created.";
const NO_CHECKER_DETAIL: &str = "Managed resource ownership validation is unavailable.";

#[tokio::test]
async fn raw_id_is_refused_when_managed_files_are_required() {
    let sdk = Arc::new(Sdk::replying(job(RAW_ID, &[])));
    let hooks = Arc::new(Hooks::default());
    let setup = Setup::new(Arc::clone(&sdk))
        .with_hooks(Arc::clone(&hooks))
        .requiring_managed_files();
    let fixture = state(setup);
    let reply = call(
        &fixture,
        "/v1/fine_tuning/jobs/ft_a/cancel",
        "{}",
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(text(&reply.body, "/error/message"), RAW_DETAIL);
    assert_eq!(text(&reply.body, "/error/type"), "internal_server_error");
    null_at(&reply, "/error/param");
    assert_eq!(text(&reply.body, "/error/code"), "400");
    assert!(sdk.calls().is_empty());
    let failures = hooks.failures();
    assert_eq!(failures.len(), 1);
    assert_eq!(
        failures[0].data,
        json_map(r#"{"fine_tuning_job_id":"ft_a"}"#)
    );
    assert!(
        failures[0].error.starts_with("http 400 "),
        "{}",
        failures[0].error
    );
}

#[tokio::test]
async fn raw_id_proceeds_when_managed_files_are_not_required() {
    let sdk = Arc::new(Sdk::replying(job(RAW_ID, &[])));
    let fixture = state(Setup::new(Arc::clone(&sdk)));
    let reply = call(
        &fixture,
        "/v1/fine_tuning/jobs/ft_a/cancel",
        "{}",
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(sdk.calls().len(), 1);
}

#[tokio::test]
async fn unified_id_without_an_ownership_hook_is_unavailable() {
    let encoded = unified(UNIFIED);
    let sdk = Arc::new(Sdk::replying(job(RAW_ID, &[])));
    let hooks = Arc::new(Hooks::default());
    let setup = Setup::new(Arc::clone(&sdk))
        .with_hooks(Arc::clone(&hooks))
        .requiring_managed_files();
    let fixture = state(setup);
    let reply = call(
        &fixture,
        &format!("/v1/fine_tuning/jobs/{encoded}/cancel"),
        "{}",
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(text(&reply.body, "/error/message"), NO_CHECKER_DETAIL);
    assert_eq!(text(&reply.body, "/error/type"), "internal_server_error");
    null_at(&reply, "/error/param");
    assert_eq!(text(&reply.body, "/error/code"), "500");
    assert!(sdk.calls().is_empty());
    assert_eq!(hooks.failures().len(), 1);
}

#[tokio::test]
async fn unified_id_without_access_is_denied() {
    let encoded = unified(UNIFIED);
    let sdk = Arc::new(Sdk::replying(job(RAW_ID, &[])));
    let hooks = Arc::new(Hooks::default());
    let setup = Setup::new(Arc::clone(&sdk))
        .with_hooks(Arc::clone(&hooks))
        .with_checker(Arc::new(Checker { allow: false }), true);
    let fixture = state(setup);
    let reply = call(
        &fixture,
        &format!("/v1/fine_tuning/jobs/{encoded}/cancel"),
        "{}",
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        text(&reply.body, "/error/message"),
        "The caller does not have access to this managed fine-tuning job id."
    );
    assert_eq!(text(&reply.body, "/error/type"), "internal_server_error");
    null_at(&reply, "/error/param");
    assert_eq!(text(&reply.body, "/error/code"), "403");
    assert!(sdk.calls().is_empty());
    assert_eq!(hooks.failures().len(), 1);
}

#[tokio::test]
async fn unified_id_without_a_router_names_the_missing_router() {
    let encoded = unified(UNIFIED);
    let sdk = Arc::new(Sdk::replying(job(RAW_ID, &[])));
    let hooks = Arc::new(Hooks::default());
    let fixture = state(Setup::new(Arc::clone(&sdk)).with_hooks(Arc::clone(&hooks)));
    let reply = call(
        &fixture,
        &format!("/v1/fine_tuning/jobs/{encoded}/cancel"),
        "{}",
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        text(&reply.body, "/error/message"),
        "{'error': 'LLM Router not initialized. Ensure models added to proxy.'}"
    );
    assert_eq!(text(&reply.body, "/error/type"), "internal_server_error");
    null_at(&reply, "/error/param");
    assert_eq!(text(&reply.body, "/error/code"), "500");
    assert!(sdk.calls().is_empty());
    assert_eq!(hooks.failures().len(), 1);
}

#[tokio::test]
async fn resolved_model_success_adds_the_hidden_unified_id() {
    let encoded = unified(UNIFIED);
    let executor = Arc::new(Executor::replying(job("ft_public", &[("model_id", "m1")])));
    let hooks = Arc::new(Hooks::default());
    let setup = Setup::new(Arc::new(Sdk::replying(job(RAW_ID, &[]))))
        .with_hooks(Arc::clone(&hooks))
        .with_checker(Arc::new(Checker { allow: true }), true)
        .with_executor(Arc::clone(&executor));
    let fixture = state(setup);
    let reply = call(
        &fixture,
        &format!("/v1/fine_tuning/jobs/{encoded}/cancel"),
        "{}",
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(text(&reply.body, "/id"), "ft_public");
    let calls = executor.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].unified_id, UNIFIED);
    // LiteLLM hands the router the raw path id; the decoded id is only the hidden one
    assert_eq!(
        calls[0].data,
        json_map(&format!(r#"{{"fine_tuning_job_id":"{encoded}"}}"#))
    );
    let successes = hooks.successes();
    assert_eq!(successes.len(), 1);
    assert_eq!(
        successes[0]
            .hidden
            .get("unified_finetuning_job_id")
            .and_then(JsonValue::as_str),
        Some(UNIFIED)
    );
    assert_eq!(successes[0].job_id, "ft_public");
}

#[tokio::test]
async fn unified_id_null_response_fails_on_hidden_params() {
    let encoded = unified(UNIFIED);
    let executor = Arc::new(Executor::returning_none());
    let hooks = Arc::new(Hooks::default());
    let setup = Setup::new(Arc::new(Sdk::replying(job(RAW_ID, &[]))))
        .with_hooks(Arc::clone(&hooks))
        .with_executor(executor);
    let fixture = state(setup);
    let reply = call(
        &fixture,
        &format!("/v1/fine_tuning/jobs/{encoded}/cancel"),
        "{}",
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        text(&reply.body, "/error/message"),
        "'NoneType' object has no attribute '_hidden_params'"
    );
    assert_eq!(text(&reply.body, "/error/type"), "internal_server_error");
    null_at(&reply, "/error/param");
    assert_eq!(text(&reply.body, "/error/code"), "500");
    assert_eq!(hooks.failures().len(), 1);
}

#[tokio::test]
async fn executor_failures_pass_through_the_converter() {
    let encoded = unified(UNIFIED);
    let executor = Arc::new(Executor::failing(CancelError::Raised {
        class: "AttributeError",
        message: String::from("the deployment lost its client"),
        status: None,
    }));
    let fixture =
        state(Setup::new(Arc::new(Sdk::replying(job(RAW_ID, &[])))).with_executor(executor));
    let reply = call(
        &fixture,
        &format!("/v1/fine_tuning/jobs/{encoded}/cancel"),
        "{}",
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        text(&reply.body, "/error/message"),
        "the deployment lost its client"
    );
    assert_eq!(text(&reply.body, "/error/code"), "500");
}
