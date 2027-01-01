#![cfg(test)]

use std::sync::Arc;

use async_trait::async_trait;
use axum::http::{Method, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_core::api::responses_id_security::ResponsesCall;
use betterlite_error::envelope::WireField;
use betterlite_models::decisions::Json;

use super::harness::{
    Answer, FakeProcessor, FakeReply, MODEL_BODY, config, detail_text, error_member, managed_id,
    master_config, no_cache_store, provider_request, read_state, router_for, send,
};
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::responses_read_routes::processor::{
    ProviderFailure, ResponsesProcessor, provider_label,
};
use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::api::vector_file_routes::tests::support::rate_limited_failure;
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::routes::tests::state_for;
use crate::state::ServerState;

const MOCK_MODEL_CONFIG: &str = "model_list:\n  - model_name: mock-model\n    litellm_params: {model: openai/mock-model, api_base: 'http://127.0.0.1:9/v1', api_key: sk-upstream}\n";

pub(super) struct FailingPreCall {
    pub(super) failure: PreCallFailure,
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
    let deployment = server
        .executor
        .deployments
        .iter()
        .find(|row| row.model_group == "mock-model")
        .expect("the mock deployment");
    assert_eq!(provider_label(deployment), "openai");
}

async fn failing_pre_call(server: &Arc<ServerState>, failure: PreCallFailure) -> Answer {
    let fake = FakeProcessor::new(FakeReply::Get);
    let processor: Arc<dyn ResponsesProcessor> = Arc::<FakeProcessor>::clone(&fake);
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

async fn assert_pre_call_failure(
    server: &Arc<ServerState>,
    failure: PreCallFailure,
    expected_status: StatusCode,
) {
    let answer = failing_pre_call(server, failure).await;
    assert_eq!(answer.status, expected_status);
    if expected_status == StatusCode::IM_A_TEAPOT {
        assert_eq!(detail_text(&answer), "expired");
        assert!(answer.header("x-litellm-call-id").is_none());
    } else {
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
}

async fn non_object_body_is_internal(server: &Arc<ServerState>) {
    let fake = FakeProcessor::new(FakeReply::Get);
    let processor: Arc<dyn ResponsesProcessor> = Arc::<FakeProcessor>::clone(&fake);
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
    let mut data = indexmap::IndexMap::new();
    data.insert(String::from("response_id"), Json::Text(returned.to_owned()));
    policy_state
        .policy
        .authorize(call, &mut data, &caller.principal)
        .expect("the echoed id decrypts");
    assert!(matches!(
        data.get("response_id"),
        Some(Json::Text(text)) if text.as_str() == plain
    ));
}

struct ManagedEcho {
    method: Method,
    suffix: &'static str,
    reply: FakeReply,
    call: ResponsesCall,
    original_id: &'static str,
}

async fn assert_managed_echo(server: &Arc<ServerState>, caller: &AuthContext, case: ManagedEcho) {
    let ManagedEcho {
        method,
        suffix,
        reply,
        call,
        original_id,
    } = case;
    let managed = managed_id(server, &caller.principal);
    let fake = FakeProcessor::new(reply);
    let processor: Arc<dyn ResponsesProcessor> = Arc::<FakeProcessor>::clone(&fake);
    let (state, _recorder) = read_state(
        server,
        ModelDefaults::default(),
        processor,
        no_cache_store(),
    );
    let router = router_for(state);
    let path = format!("/v1/responses/{managed}{suffix}");
    let request = provider_request(method, &path, MODEL_BODY, caller, "echo-call");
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
        call,
        original_id,
    );
}

async fn pre_call_failure_cases(plain: &Arc<ServerState>) {
    assert_pre_call_failure(
        plain,
        PreCallFailure::Http {
            status: 418,
            detail: JsonValue::String(String::from("expired")),
        },
        StatusCode::IM_A_TEAPOT,
    )
    .await;
    assert_pre_call_failure(
        plain,
        PreCallFailure::RateLimited(rate_limited_failure("slow down")),
        StatusCode::TOO_MANY_REQUESTS,
    )
    .await;
    non_object_body_is_internal(plain).await;
}

async fn managed_echo_cases() {
    let modeled = state_for(&config(MOCK_MODEL_CONFIG));
    provider_label_is_openai(&modeled);
    let master = state_for(&master_config());
    let caller = master_caller();
    assert_managed_echo(
        &master,
        &caller,
        ManagedEcho {
            method: Method::GET,
            suffix: "",
            reply: FakeReply::Get,
            call: ResponsesCall::Get,
            original_id: "resp_ok",
        },
    )
    .await;
    assert_managed_echo(
        &master,
        &caller,
        ManagedEcho {
            method: Method::POST,
            suffix: "/cancel",
            reply: FakeReply::Cancel,
            call: ResponsesCall::Cancel,
            original_id: "resp_cancelled",
        },
    )
    .await;
}

pub(super) async fn failure_and_echo_cases() {
    status_mapping();
    let plain = state_for(&config(""));
    pre_call_failure_cases(&plain).await;
    managed_echo_cases().await;
}
