#![cfg(test)]

mod elicitation;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::{Router, routing::post};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_mcp::client::sdk_runtime::handler::{
    ElicitationRequest, SamplingRequest, ServerRequestHandlers,
};
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::sampling_convert::response::SamplingResponse;
use betterlite_server_mcp::mcp::tool_listing::ListingRequest;
use betterlite_server_mcp::mcp::upstream_client::ClientRequest;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use http::{StatusCode, header::CONTENT_TYPE};
use rmcp::model::{ElicitationAction, ErrorCode};
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::server;
use crate::app::inference::chat_stream::tests::{booted, config};
use crate::app::mcp::state::McpState;
use crate::app::start;
use crate::routes::tests::{empty_config, executor_and_shared, state_for};
use crate::state::{ServerState, logging_wiring};

#[tokio::test]
async fn automatic_callback_handshake() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let (record, mut tasks, handshake) = server::start(&mcp, |server| {
        server.fields.allow_sampling = true;
        server.fields.allow_elicitation = true;
    })
    .await;
    let tools = server::fetch(mcp.upstream.as_ref().unwrap(), &record).await;
    assert_eq!(tools.len(), 2);
    let info = handshake.get().unwrap();
    assert!(info.capabilities.sampling.is_some());
    let elicitation = info.capabilities.elicitation.as_ref().unwrap();
    assert!(elicitation.form.is_some());
    assert!(elicitation.url.is_some());
    tasks.shutdown().await;
}

async fn handlers(
    state: &Arc<ServerState>,
    auth: Option<&UserAPIKeyAuth>,
) -> ServerRequestHandlers {
    let mcp = McpState::shared(state);
    let upstream = mcp.upstream.as_ref().unwrap();
    let record = serde_json::from_str(
        r#"{"server_id":"docs","name":"docs","transport":"http","url":"https://docs.example.org/mcp","allow_sampling":true,"allow_elicitation":true}"#,
    ).unwrap();
    let mut input = ListingRequest::default();
    input.caller.client_ip = Some("127.0.0.1");
    input.caller.auth = auth;
    let mut request = ClientRequest {
        server: &record,
        mcp_auth_header: None,
        extra_headers: input.extra_headers,
        stdio_env: None,
        subject_token: None,
        caller: input.caller,
        protocol_override: None,
    };
    let prepared = upstream
        .clients
        .create_client(&mut request, &mut McpContext::default())
        .await
        .unwrap();
    prepared.settings.handlers
}

fn sampling() -> SamplingRequest {
    serde_json::from_str(
        r#"{"messages":[{"role":"user","content":{"type":"text","text":"Hello"}}],"maxTokens":12,"metadata":{"note":"test"}}"#,
    ).unwrap()
}

fn two_model_state() -> Arc<ServerState> {
    let settings = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "model_list:
  - model_name: first
    litellm_params: {model: openai/gpt-4o, api_key: sk-test}
  - model_name: second
    litellm_params: {model: openai/gpt-4o-mini, api_key: sk-test}
",
    )
    .unwrap();
    let (executor, mut shared) = executor_and_shared(&settings, BTreeMap::new(), None);
    let mut proxy = ProxyConfigState::new(PathBuf::new(), false);
    proxy.litellm_settings.load_yaml(BTreeMap::from([(
        "default_mcp_sampling_model".to_owned(),
        JsonValue::String("second".to_owned()),
    )]));
    shared.proxy_config = Arc::new(proxy);
    Arc::new(ServerState::new(
        &settings,
        Arc::new(executor),
        Arc::new(shared),
    ))
}

#[tokio::test]
async fn configured_sampling_default() {
    let state = two_model_state();
    // The denial names the selected model before dispatch, so neither deployment needs a provider.
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([
        (
            "api_key".to_owned(),
            JsonData::String("sk-sampling".to_owned()),
        ),
        (
            "models".to_owned(),
            JsonData::Array(vec![JsonData::String("other".to_owned())]),
        ),
    ])))
    .unwrap();
    let callbacks = handlers(&state, Some(&caller)).await;
    let response = callbacks
        .sampling
        .unwrap()
        .respond(sampling())
        .await
        .unwrap();
    let SamplingResponse::Error(denial) = response else {
        panic!("expected access check on the configured model");
    };
    assert_eq!(denial.code, -1);
    assert!(denial.message.contains("model 'second'"), "{denial:?}");
}

#[tokio::test]
async fn callbacks_without_caller() {
    let state = state_for(&empty_config());
    let callbacks = handlers(&state, None).await;
    let sample = callbacks
        .sampling
        .unwrap()
        .respond(sampling())
        .await
        .unwrap();
    let SamplingResponse::Error(denial) = sample else {
        panic!("expected an authentication denial");
    };
    assert_eq!(denial.code, -1);
    assert!(denial.message.contains("authenticated user context"));
    let request = ElicitationRequest::Url {
        message: "login".to_owned(),
        url: "https://idp.example.org".to_owned(),
        elicitation_id: None,
    };
    let result = callbacks
        .elicitation
        .unwrap()
        .respond(request)
        .await
        .unwrap();
    assert_eq!(result.action, ElicitationAction::Decline);
}

async fn gateway(status: StatusCode) -> (Arc<ServerState>, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let provider = Router::new().route("/v1/chat/completions", post(move || async move {
        if status == StatusCode::TOO_MANY_REQUESTS {
            return (status, [(CONTENT_TYPE,"application/json")], r#"{"error":{"message":"slow down","type":"rate_limit_error","code":"rate_limit_exceeded"}}"#);
        }
        (status, [(CONTENT_TYPE, "application/json")],
         r#"{"id":"chatcmpl-mcp","object":"chat.completion","created":7,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"Hello."},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#)
    }));
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, provider).await.unwrap();
    });
    let yaml = config(
        &address.to_string(),
        "general_settings:\n  missing_session_id: reject\n",
    );
    let (_router, state) = Box::pin(booted(&yaml)).await;
    Box::pin(start(&state)).await.unwrap();
    (state, tasks)
}

#[tokio::test]
async fn forwards_caller_to_callbacks() {
    let (state, mut tasks) = Box::pin(gateway(StatusCode::OK)).await;
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([(
        "api_key".to_owned(),
        JsonData::String("sk-sampling".to_owned()),
    )])))
    .unwrap();
    let callbacks = handlers(&state, Some(&caller)).await;
    let result = callbacks
        .sampling
        .unwrap()
        .respond(sampling())
        .await
        .unwrap();
    let SamplingResponse::Message(message) = result else {
        panic!("expected a sampled message, got {result:?}");
    };
    assert_eq!(message.model, "gpt-4o-mini");
    let user = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let restricted = handlers(&state, Some(&user)).await;
    let denied = restricted
        .sampling
        .unwrap()
        .respond(sampling())
        .await
        .unwrap();
    let SamplingResponse::Error(error) = denied else {
        panic!("expected a model access denial");
    };
    assert_eq!(error.code, -1);
    assert!(error.message.contains("Model access denied"));
    tasks.shutdown().await;
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
}

#[tokio::test]
async fn provider_limit_is_propagated() {
    let (state, mut tasks) = Box::pin(gateway(StatusCode::TOO_MANY_REQUESTS)).await;
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([(
        "api_key".to_owned(),
        JsonData::String("sk-sampling".to_owned()),
    )])))
    .unwrap();
    let callbacks = handlers(&state, Some(&caller)).await;
    let error = callbacks
        .sampling
        .unwrap()
        .respond(sampling())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode(0));
    assert!(error.message.contains("429"));
    tasks.shutdown().await;
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
}
