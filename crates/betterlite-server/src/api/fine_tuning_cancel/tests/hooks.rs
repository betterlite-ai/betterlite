use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;

use super::support::{
    Hooks, PreCallFake, Sdk, Setup, VERSION, call, caller, context, header, job, null_at, state,
    text,
};
use crate::api::fine_tuning_cancel::ports::CancelError;

#[tokio::test]
async fn success_hook_runs_after_the_sdk_and_the_status_carries_the_call_id() {
    let sdk = Arc::new(Sdk::replying(job("ft_a", &[("model_id", "m1")])));
    let pre_call = Arc::new(PreCallFake::with_call_id("call-9"));
    let hooks = Arc::new(Hooks::default());
    let setup = Setup::new(Arc::clone(&sdk))
        .with_pre_call(pre_call)
        .with_hooks(Arc::clone(&hooks));
    let fixture = state(setup);
    let reply = call(
        &fixture,
        "/v1/fine_tuning/jobs/ft_a/cancel",
        "{}",
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(text(&reply.body, "/id"), "ft_a");
    let successes = hooks.successes();
    assert_eq!(successes.len(), 1);
    assert_eq!(successes[0].job_id, "ft_a");
    assert_eq!(
        successes[0]
            .data
            .get("litellm_call_id")
            .and_then(JsonValue::as_str),
        Some("call-9")
    );
    assert_eq!(hooks.statuses(), vec![String::from("call-9")]);
    assert_eq!(header(&reply, "x-litellm-model-id"), "m1");
    assert_eq!(header(&reply, "x-litellm-version"), VERSION);
    assert_eq!(header(&reply, "x-litellm-key-spend"), "0.0");
    assert_eq!(header(&reply, "content-type"), "application/json");
}

#[tokio::test]
async fn success_hook_replacement_replaces_the_job_and_its_headers() {
    let sdk = Arc::new(Sdk::replying(job("ft_a", &[("model_id", "m1")])));
    let hooks = Arc::new(Hooks::replacing(job(
        "ft_replaced",
        &[
            ("model_id", "m2"),
            ("cache_key", "cache-1"),
            ("api_base", "https://provider.test/v1?key=secret"),
        ],
    )));
    let setup = Setup::new(Arc::clone(&sdk)).with_hooks(Arc::clone(&hooks));
    let fixture = state(setup);
    let reply = call(
        &fixture,
        "/v1/fine_tuning/jobs/ft_a/cancel",
        "{}",
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(text(&reply.body, "/id"), "ft_replaced");
    assert_eq!(header(&reply, "x-litellm-model-id"), "m2");
    assert_eq!(header(&reply, "x-litellm-cache-key"), "cache-1");
    assert_eq!(
        header(&reply, "x-litellm-model-api-base"),
        "https://provider.test/v1"
    );
    let successes = hooks.successes();
    assert_eq!(successes[0].job_id, "ft_a");
}

#[tokio::test]
async fn status_reads_the_call_id_the_success_hook_wrote() {
    let sdk = Arc::new(Sdk::replying(job("ft_a", &[])));
    let hooks = Arc::new(Hooks::writing_call_id("call-from-hook"));
    let setup = Setup::new(Arc::clone(&sdk))
        .with_pre_call(Arc::new(PreCallFake::with_call_id("call-9")))
        .with_hooks(Arc::clone(&hooks));
    let fixture = state(setup);
    let reply = call(
        &fixture,
        "/v1/fine_tuning/jobs/ft_a/cancel",
        "{}",
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(hooks.statuses(), vec![String::from("call-from-hook")]);
}

#[tokio::test]
async fn status_defaults_to_an_empty_call_id() {
    let sdk = Arc::new(Sdk::replying(job("ft_a", &[])));
    let hooks = Arc::new(Hooks::default());
    let fixture = state(Setup::new(Arc::clone(&sdk)).with_hooks(Arc::clone(&hooks)));
    let reply = call(
        &fixture,
        "/v1/fine_tuning/jobs/ft_a/cancel",
        "{}",
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(hooks.statuses(), vec![String::new()]);
}

#[tokio::test]
async fn a_failing_success_hook_runs_the_failure_hook() {
    let sdk = Arc::new(Sdk::replying(job("ft_a", &[])));
    let hooks = Arc::new(Hooks::failing(CancelError::Raised {
        class: "TypeError",
        message: String::from("the success hook broke"),
        status: None,
    }));
    let fixture = state(Setup::new(Arc::clone(&sdk)).with_hooks(Arc::clone(&hooks)));
    let reply = call(
        &fixture,
        "/v1/fine_tuning/jobs/ft_a/cancel",
        "{}",
        &caller(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        text(&reply.body, "/error/message"),
        "the success hook broke"
    );
    assert_eq!(text(&reply.body, "/error/type"), "internal_server_error");
    null_at(&reply, "/error/param");
    assert_eq!(text(&reply.body, "/error/code"), "500");
    let failures = hooks.failures();
    assert_eq!(failures.len(), 1);
    assert!(
        failures[0].error.starts_with("raised TypeError"),
        "{}",
        failures[0].error
    );
    assert!(hooks.statuses().is_empty());
}

#[tokio::test]
async fn headers_carry_the_key_region_and_the_hidden_params() {
    let sdk = Arc::new(Sdk::replying(job(
        "ft_a",
        &[
            ("model_id", "m1"),
            ("cache_key", "cache-1"),
            ("api_base", "https://hidden.test"),
        ],
    )));
    let fixture = state(Setup::new(Arc::clone(&sdk)));
    let reply = call(
        &fixture,
        "/v1/fine_tuning/jobs/ft_a/cancel",
        "{}",
        &context(r#"{"api_key":"sk-test","allowed_model_region":"eu"}"#),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(header(&reply, "x-litellm-model-id"), "m1");
    assert_eq!(header(&reply, "x-litellm-cache-key"), "cache-1");
    assert_eq!(
        header(&reply, "x-litellm-model-api-base"),
        "https://hidden.test"
    );
    assert_eq!(header(&reply, "x-litellm-model-region"), "eu");
    assert_eq!(header(&reply, "x-litellm-version"), VERSION);
}
