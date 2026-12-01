use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use serde_json::json;

use super::support::{
    Executor, Hooks, INVALID_REQUEST, OPENAI_CONFIG, PreCallFake, ROUTER_MISSING, Reply, Sdk,
    Setup, TARGET_NAMES, assert_envelope, assert_litellm_headers, call, job, state, text,
};
use crate::api::fine_tuning_routes::{JOBS_PATH, V1_JOBS_PATH};

struct Run {
    reply: Reply,
    sdk: Arc<Sdk>,
    pre_call: Arc<PreCallFake>,
    hooks: Arc<Hooks>,
}

fn run(reply: Reply, sdk: Arc<Sdk>, pre_call: Arc<PreCallFake>, hooks: Arc<Hooks>) -> Run {
    Run {
        reply,
        sdk,
        pre_call,
        hooks,
    }
}

async fn list(uri: &str, query: &str, config: Option<&str>) -> Run {
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let pre_call = Arc::new(PreCallFake::with_call_id("call-1"));
    let hooks = Arc::new(Hooks::default());
    let setup = Setup::new(Arc::clone(&sdk))
        .with_pre_call(Arc::clone(&pre_call))
        .with_hooks(Arc::clone(&hooks))
        .with_optional_config(config);
    let reply = call(&state(setup), "GET", &format!("{uri}?{query}"), "").await;
    run(reply, sdk, pre_call, hooks)
}

#[tokio::test]
async fn list_target_model_and_pagination() {
    assert_pagination_aliases().await;
    assert_absent_pagination_stays_null().await;
    assert_literal_values_are_kept().await;
    assert_query_validation_runs_before_handler().await;
    assert_target_uses_router_page().await;
    assert_target_names_must_be_one().await;
    assert_target_without_router_is_500().await;
    assert_empty_target_falls_through().await;
    assert_no_selection_is_400().await;
}

async fn assert_pagination_aliases() {
    for uri in [V1_JOBS_PATH, JOBS_PATH] {
        let listed = list(
            uri,
            "custom_llm_provider=openai&after=ft_prev&limit=7",
            Some(OPENAI_CONFIG),
        )
        .await;
        assert_eq!(listed.reply.status, StatusCode::OK);
        assert_eq!(text(&listed.reply.body, "/object"), "list");
        assert_eq!(
            listed.reply.body.pointer("/has_more").cloned(),
            Some(json!(false))
        );
        assert_litellm_headers(&listed.reply);
        let record = &listed.sdk.list_calls()[0];
        assert_eq!(record.after.as_deref(), Some("ft_prev"));
        assert_eq!(record.limit, Some(7));
        assert_eq!(record.provider.as_deref(), Some("openai"));
        assert_eq!(record.api_base.as_deref(), Some("https://openai.mock"));
        // the provider branch returns before the success hook and the status update
        assert!(listed.hooks.successes().is_empty());
        assert!(listed.hooks.statuses().is_empty());
    }
}

async fn assert_absent_pagination_stays_null() {
    let listed = list(
        V1_JOBS_PATH,
        "custom_llm_provider=openai",
        Some(OPENAI_CONFIG),
    )
    .await;
    assert_eq!(listed.reply.status, StatusCode::OK);
    let record = &listed.sdk.list_calls()[0];
    assert_eq!(record.after, None);
    assert_eq!(record.limit, None);
}

async fn assert_literal_values_are_kept() {
    let listed = list(
        V1_JOBS_PATH,
        "custom_llm_provider=openai&after=&limit=0",
        Some(OPENAI_CONFIG),
    )
    .await;
    assert_eq!(listed.reply.status, StatusCode::OK);
    let record = &listed.sdk.list_calls()[0];
    assert_eq!(record.after.as_deref(), Some(""));
    assert_eq!(record.limit, Some(0));
}

async fn assert_query_validation_runs_before_handler() {
    for (query, kind) in [
        ("custom_llm_provider=bad", "literal_error"),
        ("custom_llm_provider=openai&limit=abc", "int_parsing"),
    ] {
        let listed = list(V1_JOBS_PATH, query, Some(OPENAI_CONFIG)).await;
        assert_eq!(listed.reply.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(text(&listed.reply.body, "/detail/0/type"), kind);
        assert!(listed.pre_call.calls().is_empty());
        assert!(listed.sdk.list_calls().is_empty());
    }
}

async fn assert_target_uses_router_page() {
    let sdk = Arc::new(Sdk::replying(job("ft_a")));
    let executor = Arc::new(Executor::replying(job("ft_public")));
    let hooks = Arc::new(Hooks::default());
    let setup = Setup::new(Arc::clone(&sdk))
        .with_hooks(Arc::clone(&hooks))
        .with_executor(Arc::clone(&executor));
    let uri = format!("{V1_JOBS_PATH}?target_model_names=%20a%20&after=ft_prev&limit=7");
    let reply = call(&state(setup), "GET", &uri, "").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(text(&reply.body, "/object"), "list");
    let record = &executor.calls()[0];
    assert_eq!(record.operation, "list");
    assert_eq!(
        record.data.get("model").and_then(JsonValue::as_str),
        Some(" a ")
    );
    assert_eq!(record.after.as_deref(), Some("ft_prev"));
    assert_eq!(record.limit, Some(7));
    // the router branch answers before the headers, hooks and status update
    assert!(reply.headers.get("x-litellm-model-id").is_none());
    assert!(hooks.successes().is_empty());
    assert!(hooks.statuses().is_empty());
    assert!(sdk.list_calls().is_empty());
}

async fn assert_target_names_must_be_one() {
    for target in ["a,b", "a,"] {
        let executor = Arc::new(Executor::replying(job("ft_public")));
        let setup =
            Setup::new(Arc::new(Sdk::replying(job("ft_a")))).with_executor(Arc::clone(&executor));
        let uri = format!("{V1_JOBS_PATH}?target_model_names={target}");
        let reply = call(&state(setup), "GET", &uri, "").await;
        assert_envelope(
            &reply,
            StatusCode::BAD_REQUEST,
            "internal_server_error",
            "400",
        );
        assert_eq!(text(&reply.body, "/error/message"), TARGET_NAMES);
        assert!(executor.calls().is_empty());
    }
}

async fn assert_target_without_router_is_500() {
    let setup = Setup::new(Arc::new(Sdk::replying(job("ft_a"))));
    let uri = format!("{V1_JOBS_PATH}?target_model_names=a");
    let reply = call(&state(setup), "GET", &uri, "").await;
    assert_envelope(
        &reply,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        "500",
    );
    assert_eq!(text(&reply.body, "/error/message"), ROUTER_MISSING);
}

async fn assert_empty_target_falls_through() {
    let listed = list(
        V1_JOBS_PATH,
        "target_model_names=&custom_llm_provider=openai",
        Some(OPENAI_CONFIG),
    )
    .await;
    assert_eq!(listed.reply.status, StatusCode::OK);
    assert_eq!(
        listed.sdk.list_calls()[0].provider.as_deref(),
        Some("openai")
    );
}

async fn assert_no_selection_is_400() {
    let listed = list(V1_JOBS_PATH, "", Some(OPENAI_CONFIG)).await;
    assert_envelope(
        &listed.reply,
        StatusCode::BAD_REQUEST,
        "internal_server_error",
        "400",
    );
    assert_eq!(text(&listed.reply.body, "/error/message"), INVALID_REQUEST);
    assert!(listed.sdk.list_calls().is_empty());
    assert_eq!(
        listed.hooks.failures()[0]
            .data
            .get("litellm_call_id")
            .and_then(JsonValue::as_str),
        Some("call-1")
    );
}
