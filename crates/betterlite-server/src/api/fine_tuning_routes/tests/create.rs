use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;

use super::support::{
    CREATE, Checker, Hooks, INVALID_REQUEST, OPENAI_CONFIG, OWNERSHIP_UNAVAILABLE, PreCallFake,
    RAW_FILE, ROUTER_MISSING_DETAIL, Reply, Sdk, Setup, assert_envelope, call, header, job,
    object_of, state, text, unified,
};
use crate::api::fine_tuning_routes::{JOBS_PATH, V1_JOBS_PATH};
use crate::pre_call::route_type::RouteType;

#[rstest]
#[case::without_v1(JOBS_PATH)]
#[case::with_v1(V1_JOBS_PATH)]
#[tokio::test]
async fn create_job_aliases_and_validation(#[case] uri: &str) {
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let pre_call = Arc::new(PreCallFake::with_call_id("call-1"));
    let hooks = Arc::new(Hooks::default());
    let setup = Setup::new(Arc::clone(&sdk))
        .with_pre_call(Arc::clone(&pre_call))
        .with_hooks(Arc::clone(&hooks))
        .with_config(OPENAI_CONFIG);
    let reply = call(&state(setup), "POST", uri, CREATE).await;
    assert_created(&reply, &sdk, &hooks, "call-1");
    let records = pre_call.calls();
    assert_eq!(records[0].route_type, RouteType::CreateFineTuningJob);
    assert_eq!(records[0].version.as_deref(), Some(super::support::VERSION));
    assert!(records[0].model.is_none());
    assert!(!records[0].skip_guardrails);
    assert_validation_cases().await;
}

#[tokio::test]
async fn create_model_dump_fields() {
    let body = concat!(
        r#"{"model":"m","training_file":"f","custom_llm_provider":"openai","#,
        r#""seed":0,"suffix":"","integrations":[],"validation_file":"","#,
        r#""hyperparameters":{"n_epochs":null,"batch_size":"auto","extra_h":1},"#,
        r#""extra_field":{"a":1},"null_extra":null}"#
    );
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let pre_call = Arc::new(PreCallFake::with_call_id("call-1"));
    let setup = Setup::new(Arc::clone(&sdk))
        .with_pre_call(Arc::clone(&pre_call))
        .with_config(OPENAI_CONFIG);
    let reply = call(&state(setup), "POST", V1_JOBS_PATH, body).await;
    assert_eq!(reply.status, StatusCode::OK);
    let record = &sdk.create_calls()[0];
    assert_eq!(record.seed, Some(0));
    assert_eq!(record.suffix.as_deref(), Some(""));
    assert_eq!(record.validation_file.as_deref(), Some(""));
    assert_eq!(record.integrations, JsonValue::Array(Vec::new()));
    let expected_hyperparameters = object_of(&[
        ("batch_size", JsonValue::from("auto")),
        ("extra_h", JsonValue::from(1_i64)),
    ]);
    assert_eq!(record.hyperparameters, expected_hyperparameters);
    let data = &pre_call.calls()[0].data;
    assert_eq!(
        data.get("extra_field").cloned(),
        Some(object_of(&[("a", JsonValue::from(1_i64))]))
    );
    assert_eq!(data.get("seed").cloned(), Some(JsonValue::from(0_i64)));
    assert!(!data.contains_key("null_extra"));
}

#[tokio::test]
async fn create_provider_reaches_the_sdk_without_a_config_entry() {
    let body = r#"{"model":"m","training_file":"f","custom_llm_provider":"azure"}"#;
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let reply = call(
        &state(Setup::new(Arc::clone(&sdk)).with_config("[]")),
        "POST",
        V1_JOBS_PATH,
        body,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let record = &sdk.create_calls()[0];
    assert_eq!(record.provider, "azure");
    assert!(record.api_base.is_none());
}

#[tokio::test]
async fn create_config_overlays_caller_fields() {
    let body = r#"{"model":"caller-model","training_file":"f","custom_llm_provider":"openai"}"#;
    let config = r#"[{"custom_llm_provider":"openai","model":"config-model","api_base":"https://cfg.mock"}]"#;
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let setup = Setup::new(Arc::clone(&sdk)).with_config(config);
    let reply = call(&state(setup), "POST", V1_JOBS_PATH, body).await;
    assert_eq!(reply.status, StatusCode::OK);
    let record = &sdk.create_calls()[0];
    assert_eq!(record.model, "config-model");
    assert_eq!(record.api_base.as_deref(), Some("https://cfg.mock"));
}

#[tokio::test]
async fn create_without_provider_is_500() {
    assert_missing_provider(r#"{"model":"m","training_file":"file_train"}"#).await;
    assert_missing_provider(
        r#"{"model":"m","training_file":"file_train","custom_llm_provider":null}"#,
    )
    .await;
}

async fn assert_missing_provider(body: &str) {
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let pre_call = Arc::new(PreCallFake::with_call_id("call-1"));
    let hooks = Arc::new(Hooks::default());
    let setup = Setup::new(Arc::clone(&sdk))
        .with_pre_call(Arc::clone(&pre_call))
        .with_hooks(Arc::clone(&hooks));
    let reply = call(&state(setup), "POST", V1_JOBS_PATH, body).await;
    assert_envelope(
        &reply,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        "500",
    );
    assert_eq!(text(&reply.body, "/error/message"), INVALID_REQUEST);
    assert!(sdk.create_calls().is_empty());
    assert_eq!(pre_call.calls().len(), 1);
    assert_eq!(hooks.failures().len(), 1);
}

#[tokio::test]
async fn create_managed_file_order() {
    assert_raw_training_file_rejected().await;
    assert_training_file_checked_before_validation().await;
    let checker_setup = Setup::new(Arc::new(Sdk::replying(job("ft_a")))).requiring_managed_files();
    assert_unified_without(checker_setup, OWNERSHIP_UNAVAILABLE).await;
    let router_setup = Setup::new(Arc::new(Sdk::replying(job("ft_a"))));
    assert_unified_without(router_setup, ROUTER_MISSING_DETAIL).await;
    assert_unified_routing_rewrites_training_file().await;
}

#[tokio::test]
async fn create_sdk_none_is_the_invalid_request_error() {
    let sdk = Arc::new(Sdk::returning_none());
    let reply = call(
        &state(Setup::new(sdk).with_config(OPENAI_CONFIG)),
        "POST",
        V1_JOBS_PATH,
        CREATE,
    )
    .await;
    assert_envelope(
        &reply,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        "500",
    );
    assert_eq!(text(&reply.body, "/error/message"), INVALID_REQUEST);
}

#[tokio::test]
async fn create_resolved_none_reports_the_training_file_attribute_error() {
    let encoded = unified("litellm_proxy:model:file:abc");
    let body = object_of(&[
        ("model", JsonValue::from("m")),
        ("training_file", JsonValue::String(encoded)),
    ])
    .to_string();
    let executor = Arc::new(super::support::Executor::returning_none());
    let setup = Setup::new(Arc::new(Sdk::returning_none())).with_executor(executor);
    let reply = call(&state(setup), "POST", V1_JOBS_PATH, &body).await;
    assert_envelope(
        &reply,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        "500",
    );
    assert_eq!(
        text(&reply.body, "/error/message"),
        "'NoneType' object has no attribute 'training_file' and no __dict__ for setting new attributes"
    );
}

fn assert_created(reply: &Reply, sdk: &Sdk, hooks: &Hooks, call_id: &str) {
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(text(&reply.body, "/id"), "ft_a");
    assert_eq!(text(&reply.body, "/status"), "queued");
    assert_eq!(header(reply, "x-litellm-model-id"), "m1");
    assert_eq!(header(reply, "x-litellm-cache-key"), "cache-1");
    assert_eq!(header(reply, "x-litellm-version"), super::support::VERSION);
    assert_sdk_created(sdk);
    assert_eq!(hooks.statuses(), vec![call_id]);
    assert_eq!(hooks.successes().len(), 1);
}

fn assert_sdk_created(sdk: &Sdk) {
    let records = sdk.create_calls();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].model, "gpt-4o-mini");
    assert_eq!(records[0].training_file, "file_train");
    assert_eq!(records[0].provider, "openai");
    assert_eq!(records[0].api_base.as_deref(), Some("https://openai.mock"));
    assert_eq!(records[0].api_key.as_deref(), Some("sk-oa"));
    assert!(records[0].is_async);
}

async fn assert_validation_cases() {
    assert_validation(r#"{"training_file":"file_train"}"#, "missing").await;
    assert_validation(r#"{"model":"m"}"#, "missing").await;
    assert_validation(
        r#"{"model":"m","training_file":"f","custom_llm_provider":"unknown"}"#,
        "literal_error",
    )
    .await;
    assert_validation(r#"{"model":5,"training_file":"f"}"#, "string_type").await;
    assert_validation(
        r#"{"model":"m","training_file":"f","integrations":"not-a-list"}"#,
        "list_type",
    )
    .await;
    assert_validation(
        r#"{"model":"m","training_file":"f","seed":"abc"}"#,
        "int_type",
    )
    .await;
}

async fn assert_validation(body: &str, kind: &str) {
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let pre_call = Arc::new(PreCallFake::default());
    let setup = Setup::new(Arc::clone(&sdk)).with_pre_call(Arc::clone(&pre_call));
    let reply = call(&state(setup), "POST", V1_JOBS_PATH, body).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(text(&reply.body, "/detail/0/type"), kind);
    assert!(reply.body.get("error").is_none());
    assert!(pre_call.calls().is_empty());
    assert!(sdk.create_calls().is_empty());
}

async fn assert_raw_training_file_rejected() {
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let pre_call = Arc::new(PreCallFake::with_call_id("call-1"));
    let hooks = Arc::new(Hooks::default());
    let setup = Setup::new(Arc::clone(&sdk))
        .with_pre_call(Arc::clone(&pre_call))
        .with_hooks(Arc::clone(&hooks))
        .with_checker(Arc::new(Checker { allow: true }), true);
    let reply = call(&state(setup), "POST", V1_JOBS_PATH, CREATE).await;
    assert_envelope(
        &reply,
        StatusCode::BAD_REQUEST,
        "internal_server_error",
        "400",
    );
    assert_eq!(text(&reply.body, "/error/message"), RAW_FILE);
    assert_eq!(pre_call.calls().len(), 1);
    assert!(sdk.create_calls().is_empty());
    assert_eq!(
        hooks.failures()[0]
            .data
            .get("litellm_call_id")
            .and_then(JsonValue::as_str),
        Some("call-1")
    );
}

async fn assert_training_file_checked_before_validation() {
    let encoded = unified("litellm_proxy:model:file:abc");
    let body = object_of(&[
        ("model", JsonValue::from("m")),
        ("training_file", JsonValue::String(encoded)),
        ("validation_file", JsonValue::from("file_val")),
    ])
    .to_string();
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let setup = Setup::new(sdk).with_checker(Arc::new(Checker { allow: false }), true);
    let reply = call(&state(setup), "POST", V1_JOBS_PATH, &body).await;
    assert_envelope(
        &reply,
        StatusCode::FORBIDDEN,
        "internal_server_error",
        "403",
    );
    assert_eq!(
        text(&reply.body, "/error/message"),
        "The caller does not have access to this managed file id."
    );
}

async fn assert_unified_without(setup: Setup, message: &str) {
    let encoded = unified("litellm_proxy:model:file:abc");
    let body = object_of(&[
        ("model", JsonValue::from("m")),
        ("training_file", JsonValue::String(encoded)),
    ])
    .to_string();
    let reply = call(&state(setup), "POST", V1_JOBS_PATH, &body).await;
    assert_envelope(
        &reply,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        "500",
    );
    assert_eq!(text(&reply.body, "/error/message"), message);
}

async fn assert_unified_routing_rewrites_training_file() {
    let decoded = "litellm_proxy:model:file:abc";
    let encoded = unified(decoded);
    let body = object_of(&[
        ("model", JsonValue::from("m")),
        ("training_file", JsonValue::String(encoded)),
        ("custom_llm_provider", JsonValue::from("openai")),
        ("validation_file", JsonValue::Null),
    ])
    .to_string();
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let executor = Arc::new(super::support::Executor::replying(job("ft_public")));
    let hooks = Arc::new(Hooks::default());
    let setup = Setup::new(Arc::clone(&sdk))
        .with_hooks(Arc::clone(&hooks))
        .with_checker(Arc::new(Checker { allow: true }), true)
        .with_executor(Arc::clone(&executor))
        .with_config(OPENAI_CONFIG);
    let reply = call(&state(setup), "POST", V1_JOBS_PATH, &body).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(text(&reply.body, "/id"), "ft_public");
    assert_eq!(text(&reply.body, "/training_file"), decoded);
    assert_eq!(header(&reply, "x-litellm-model-id"), "m1");
    let calls = executor.calls();
    assert_eq!(calls[0].unified_id.as_deref(), Some(decoded));
    assert!(sdk.create_calls().is_empty());
    let hidden = &hooks.successes()[0].hidden;
    assert_eq!(
        hidden.get("unified_file_id").cloned(),
        Some(JsonValue::from(decoded))
    );
}
