use std::sync::{Arc, Mutex};

use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::Utc;

use super::{BodyResponse, ProviderCompletion, authorize, body_response};
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::responses_read_routes::error::{denial_response, internal};
use crate::api::responses_read_routes::processor::{
    ProviderBody, ProviderOperation, ProviderOutcome, read_failed,
};
use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::app::inference::success_logging::{FullReply, SuccessExit};
use crate::pre_call::step_port::PreCallOutput;
use crate::routes::chat::call_hooks::{CallFailure, during_call};

// base_process_llm_request after the pre-call step: the deferral flag, the during-call hook beside the call, then the success steps
pub(super) async fn finish_provider(
    state: &ResponsesReadState,
    completion: ProviderCompletion<'_>,
    output: PreCallOutput,
) -> Response {
    let operation = completion.operation;
    let call_id = output.logging.litellm_call_id.clone();
    let mut data = match authorize(state, completion.context, output.data, operation) {
        Ok(routed) => routed,
        Err(error) => {
            return denial_response(error.to_string(), error.status_code(), Some(&call_id));
        }
    };
    // add_litellm_data_to_request writes litellm_call_id into data, which the failure answer reads
    data.entry(String::from("litellm_call_id"))
        .or_insert_with(|| JsonValue::String(call_id.clone()));
    let mut read = ReadCall {
        state,
        auth: completion.auth,
        data,
        logging: Arc::new(Mutex::new(output.logging)),
    };
    let outcome = match served(&mut read, operation, &call_id).await {
        Ok(outcome) => outcome,
        Err(response) => return *response,
    };
    Box::pin(body_response(BodyResponse {
        state,
        key: completion.key,
        call_id: &call_id,
        context: completion.context,
        operation,
        outcome: &outcome,
        request_data: read.data,
        client_model: completion.client_model,
        auth: read.auth,
        request_headers: completion.request_headers,
    }))
    .await
}

// one read's self.data and logging_obj, as base_process_llm_request holds them
struct ReadCall<'call> {
    state: &'call ResponsesReadState,
    auth: &'call UserAPIKeyAuth,
    data: JsonMap,
    logging: Arc<Mutex<LoggingState>>,
}

// the deferral flag, the call beside the during-call hook, the spawned status, then the post-call hook the success log waits on when deferred
async fn served(
    read: &mut ReadCall<'_>,
    operation: ProviderOperation,
    call_id: &str,
) -> Result<ProviderOutcome, Box<Response>> {
    let state = read.state;
    let auth = read.auth;
    let exit = SuccessExit::for_server(&state.server)
        .map_err(|error| Box::new(internal(&error.to_string())))?;
    // a read never streams
    exit.defer_for_guardrails(&read.logging, false).await;
    let invoked = state
        .processor
        .invoke(operation, read.data.clone(), auth, &read.logging);
    let call_type = hook_call_type(operation);
    let logs = &state.hooks.logging;
    let called = during_call(logs, auth, call_type, &mut read.data, invoked).await;
    let mut outcome = match called {
        Ok(outcome) => outcome,
        Err(CallFailure::Call(response)) => return Err(response),
        Err(CallFailure::Hook(error)) => {
            let failure = LlmApiFailure::from(error);
            let data = read.data.clone();
            return Err(Box::new(
                read_failed(&state.server, failure, data, auth).await,
            ));
        }
    };
    state.hooks.succeeded(call_id);
    let reply = full_reply(&outcome).map_err(|error| Box::new(internal(&error.to_string())))?;
    let post_call = post_call(state, &mut read.data, auth, &read.logging, &outcome.body);
    let hooked = exit
        .log_around_hook(&read.logging, reply, post_call)
        .await?;
    outcome.body = hooked;
    Ok(outcome)
}

// CallType has alist_input_items alone; LiteLLM hands the other reads' route types to the hook as they are
fn hook_call_type(operation: ProviderOperation) -> HookCallType {
    match operation {
        ProviderOperation::InputItems => HookCallType::Known(CallType::AlistInputItems),
        ProviderOperation::Get | ProviderOperation::Delete | ProviderOperation::Cancel => {
            HookCallType::Unlisted(<&'static str>::from(operation.route_type()))
        }
    }
}

// post_call_success_hook's answer is the body the route then overrides and encrypts; a hook error answers through the route step
async fn post_call(
    state: &ResponsesReadState,
    data: &mut JsonMap,
    auth: &UserAPIKeyAuth,
    logging: &Arc<Mutex<LoggingState>>,
    body: &ProviderBody,
) -> Result<ProviderBody, Box<Response>> {
    let sent = provider_json(body).map_err(|error| Box::new(internal(&error.to_string())))?;
    let hooks = &state.hooks;
    let hooked = hooks.post_success(data, auth, sent, Some(Arc::as_ref(logging)));
    let answered = match hooked.await {
        Ok(answered) => answered,
        Err(error) => {
            let failure = LlmApiFailure::from(error);
            let response = read_failed(&state.server, failure, data.clone(), auth).await;
            return Err(Box::new(response));
        }
    };
    let reparsed = match body {
        ProviderBody::Response(_) => transcode(&answered).map(ProviderBody::Response),
        ProviderBody::Delete(_) => transcode(&answered).map(ProviderBody::Delete),
        ProviderBody::InputItems(_) => transcode(&answered).map(ProviderBody::InputItems),
    };
    reparsed.map_err(|error| Box::new(internal(&error.to_string())))
}

pub(super) fn provider_json(body: &ProviderBody) -> Result<JsonValue, ResponseRewriteError> {
    match body {
        ProviderBody::Response(response) => transcode(response),
        ProviderBody::Delete(result) => transcode(result),
        ProviderBody::InputItems(items) => transcode(items),
    }
}

// the call's own answer with its _hidden_params, logged before the post-call hook or the route rewrites it
fn full_reply(outcome: &ProviderOutcome) -> Result<FullReply, ResponseRewriteError> {
    let mut logged: Json = match &outcome.body {
        ProviderBody::Response(response) => transcode(response)?,
        ProviderBody::Delete(result) => transcode(result)?,
        ProviderBody::InputItems(items) => items.clone(),
    };
    if let Json::Object(fields) = &mut logged {
        fields.insert(String::from("_hidden_params"), transcode(&outcome.hidden)?);
    }
    let result = match &outcome.body {
        ProviderBody::InputItems(_) => SuccessResult::Other(logged),
        ProviderBody::Response(_) | ProviderBody::Delete(_) => SuccessResult::Typed(logged),
    };
    Ok(FullReply {
        result,
        answered_at: Utc::now().fixed_offset(),
    })
}
