#![cfg(test)]

use std::sync::Arc;

use async_trait::async_trait;
use axum::http::{Method, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_core::api::responses_id_security::ResponsesCall;
use betterlite_error::envelope::WireField;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::harness::{
    Answer, FakeProcessor, FakeReply, MODEL_BODY, config, detail_text, error_member, managed_id,
    master_config, no_cache_store, provider_request, read_state, router_for, send, text_at,
};
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::responses_read_routes::policy::ResponsesIdPolicy as _;
use crate::api::responses_read_routes::processor::{
    ProviderFailure, ResponsesProcessor, provider_label,
};
use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::api::vector_file_routes::tests::support::rate_limited_failure;
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call_step::{PreCall, PreCallInput, PreCallOutput};
use crate::routes::tests::state_for;
use crate::routing::simple_shuffle::pick_deployment;
use crate::state::ServerState;

const MOCK_MODEL_CONFIG: &str = "model_list:\n  - model_name: mock-model\n    litellm_params: {model: openai/mock-model, api_base: 'http://127.0.0.1:9/v1', api_key: sk-upstream}\n";

struct FailingPreCall {
    failure: PreCallFailure,
}

#[async_trait]
impl PreCall<MessagesKey> for FailingPreCall {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, MessagesKey>,
    ) -> Result<PreCallOutput, PreCallError> {
        Err(PreCallError {
            failure: self.failure.clone(),
            data: input.data,
        })
    }
}

fn status_mapping() {
    let cases = [
        (400_u16, "invalid_request_error"),
        (401, "authentication_error"),
        (403, "permission_error"),
        (429, "rate_limit_error"),
        (499, "invalid_request_error"),
        (500, "internal_server_error"),
        (599, "internal_server_error"),
    ];
    for (status, kind) in cases {
        let failure = ProviderFailure::status(status, String::from("mapped"));
        assert_eq!(failure.status, status);
        assert_eq!(failure.error_type, WireField::Text(String::from(kind)));
    }
}

fn provider_label_is_openai(server: &Arc<ServerState>) {
    let deployment =
        pick_deployment(server.executor.as_ref(), "mock-model").expect("the mock deployment");
    assert_eq!(provider_label(deployment), "openai");
}

async fn failing_pre_call(server: &Arc<ServerState>, failure: PreCallFailure) -> Answer {
    let fake = FakeProcessor::new(FakeReply::Get);
    let processor: Arc<dyn ResponsesProcessor> = Arc::clone(&fake);
    let (mut state, _recorder) = read_state(
        server,
        ModelDefaults::default(),
        processor,
        no_cache_store(),
    );
    state.pre_call = Arc::new(FailingPreCall { failure });
    let router = router_for(state);
    let caller = master_caller();
    let request = provider_request(
        Method::GET,
        "/v1/responses/resp_pre",
        MODEL_BODY,
        &caller,
        "failure-call",
    );
    send(&router, request).await
}

async fn http_pre_call_failure(server: &Arc<ServerState>) {
    let answer = failing_pre_call(
        server,
        PreCallFailure::Http {
            status: 418,
            detail: JsonValue::String(String::from("expired")),
        },
    )
    .await;
    assert_eq!(answer.status, StatusCode::IM_A_TEAPOT);
    assert_eq!(detail_text(&answer), "expired");
    assert!(answer.header("x-litellm-call-id").is_none());
}

async fn rate_limited_pre_call_failure(server: &Arc<ServerState>) {
    let answer = failing_pre_call(
        server,
        PreCallFailure::RateLimited(rate_limited_failure("slow down")),
    )
    .await;
    assert_eq!(answer.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        error_member(&answer.json(), "message"),
        JsonValue::String(String::from("slow down"))
    );
    assert_eq!(
        error_member(&answer.json(), "type"),
        JsonValue::String(String::from("rate_limit_error"))
    );
    assert_eq!(
        error_member(&answer.json(), "code"),
        JsonValue::String(String::from("429"))
    );
}

async fn non_object_body_is_internal(server: &Arc<ServerState>) {
    let fake = FakeProcessor::new(FakeReply::Get);
    let processor: Arc<dyn ResponsesProcessor> = Arc::clone(&fake);
    let (state, _recorder) = read_state(
        server,
        ModelDefaults::default(),
        processor,
        no_cache_store(),
    );
    let router = router_for(state);
    let caller = master_caller();
    let request = provider_request(
        Method::GET,
        "/v1/responses/resp_list",
        "[1,2]",
        &caller,
        "body-call",
    );
    let answer = send(&router, request).await;
    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error_member(&answer.json(), "type"),
        JsonValue::String(String::from("internal_server_error"))
    );
    assert!(fake.calls().is_empty());
}

fn assert_encrypted_echo(
    policy_state: &ResponsesReadState,
    caller: &AuthContext,
    returned: &str,
    call: ResponsesCall,
    plain: &str,
) {
    assert_ne!(returned, plain);
    let mut data = JsonMap::new();
    data.insert(
        String::from("response_id"),
        JsonValue::String(returned.to_owned()),
    );
    policy_state
        .policy
        .authorize(call, &mut data, &caller.principal)
        .expect("the echoed id decrypts");
    assert_eq!(text_at(&data, "response_id").as_deref(), Some(plain));
}

async fn managed_get_echo(server: &Arc<ServerState>, caller: &AuthContext) {
    let managed = managed_id(server, &caller.principal);
    let fake = FakeProcessor::new(FakeReply::Get);
    let processor: Arc<dyn ResponsesProcessor> = Arc::clone(&fake);
    let (state, _recorder) = read_state(
        server,
        ModelDefaults::default(),
        processor,
        no_cache_store(),
    );
    let router = router_for(state);
    let path = format!("/v1/responses/{managed}");
    let request = provider_request(Method::GET, &path, MODEL_BODY, caller, "echo-call");
    let answer = send(&router, request).await;
    assert_eq!(answer.status, StatusCode::OK);
    let returned = answer
        .json()
        .get("id")
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
        .expect("the response id");
    assert_encrypted_echo(
        &ResponsesReadState::from_server(server),
        caller,
        &returned,
        ResponsesCall::Get,
        "resp_ok",
    );
}

async fn managed_cancel_echo(server: &Arc<ServerState>, caller: &AuthContext) {
    let managed = managed_id(server, &caller.principal);
    let fake = FakeProcessor::new(FakeReply::Cancel);
    let processor: Arc<dyn ResponsesProcessor> = Arc::clone(&fake);
    let (state, _recorder) = read_state(
        server,
        ModelDefaults::default(),
        processor,
        no_cache_store(),
    );
    let router = router_for(state);
    let path = format!("/v1/responses/{managed}/cancel");
    let request = provider_request(Method::POST, &path, MODEL_BODY, caller, "echo-call");
    let answer = send(&router, request).await;
    assert_eq!(answer.status, StatusCode::OK);
    let returned = answer
        .json()
        .get("id")
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
        .expect("the response id");
    assert_encrypted_echo(
        &ResponsesReadState::from_server(server),
        caller,
        &returned,
        ResponsesCall::Cancel,
        "resp_cancelled",
    );
}

pub(super) async fn failure_and_echo_cases() {
    status_mapping();
    let plain = state_for(&config(""));
    http_pre_call_failure(&plain).await;
    rate_limited_pre_call_failure(&plain).await;
    non_object_body_is_internal(&plain).await;
    let modeled = state_for(&config(MOCK_MODEL_CONFIG));
    provider_label_is_openai(&modeled);
    let master = state_for(&master_config());
    let caller = master_caller();
    managed_get_echo(&master, &caller).await;
    managed_cancel_echo(&master, &caller).await;
}
