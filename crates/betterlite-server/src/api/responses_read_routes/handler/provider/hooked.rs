use std::sync::{Arc, Mutex, PoisonError};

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
use chrono::{DateTime, FixedOffset};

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
    Box::pin(body_response(&BodyResponse {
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
        logging: &read.logging,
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

// the deferral flag, the call beside the during-call hook, the spawned status, then the post-call hook a deferred success log waits on
async fn served(
    read: &mut ReadCall<'_>,
    operation: ProviderOperation,
    call_id: &str,
) -> Result<ProviderOutcome, Box<Response>> {
    let state = read.state;
    let auth = read.auth;
    // common_processing_pre_call_logic always sets data["model"], so a read the body names no model for routes with None
    read.data
        .entry(String::from("model"))
        .or_insert(JsonValue::Null);
    let exit = SuccessExit::for_server(&state.server)
        .map_err(|error| Box::new(internal(&error.to_string())))?;
    // a read never streams
    exit.defer_for_guardrails(&read.logging, false).await;
    let sent = read.data.clone();
    let invoked = answered(&exit, state, operation, sent, auth, &read.logging);
    let call_type = hook_call_type(operation);
    let logs = &state.hooks.logging;
    let called = during_call(logs, auth, call_type, &mut read.data, invoked).await;
    let (mut outcome, deferred) = match called {
        Ok(answer) => answer,
        Err(failed) => {
            // the gather settled on one error, so the failure hook runs once for it
            let failure = match failed {
                CallFailure::Call(failure) => failure,
                CallFailure::Hook(error) => LlmApiFailure::from(error),
            };
            let data = read.data.clone();
            let response = read_failed(state, failure, data, auth, &read.logging).await;
            return Err(Box::new(response));
        }
    };
    state.hooks.succeeded(call_id);
    let hooked = post_call(read, &outcome.body, &mut outcome.hidden).await;
    if let (Ok(_), Some(reply)) = (&hooked, deferred) {
        exit.log_full_reply(&read.logging, reply);
    }
    outcome.body = hooked?;
    Ok(outcome)
}

// the routed call; wrapper_async logs its reply the moment it answers, unless a post_call guardrail deferred the log to after the hook
async fn answered(
    exit: &SuccessExit,
    state: &ResponsesReadState,
    operation: ProviderOperation,
    data: JsonMap,
    auth: &UserAPIKeyAuth,
    logging: &Arc<Mutex<LoggingState>>,
) -> Result<(ProviderOutcome, Option<FullReply>), LlmApiFailure> {
    let outcome = state
        .processor
        .invoke(operation, data, auth, logging)
        .await?;
    let reply = full_reply(&outcome, exit.handler.clock.now())
        .map_err(|error| LlmApiFailure::from((500_u16, JsonValue::String(error.to_string()))))?;
    let locked = logging.lock().unwrap_or_else(PoisonError::into_inner);
    let deferred = locked.deferred.defer_async_logging;
    drop(locked);
    if deferred {
        return Ok((outcome, Some(reply)));
    }
    exit.log_full_reply(logging, reply);
    Ok((outcome, None))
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
    read: &mut ReadCall<'_>,
    body: &ProviderBody,
    hidden: &mut JsonMap,
) -> Result<ProviderBody, Box<Response>> {
    let state = read.state;
    let sent = provider_json(body).map_err(|error| Box::new(internal(&error.to_string())))?;
    let logging = Some(Arc::as_ref(&read.logging));
    let hooked = state
        .hooks
        .post_success(&mut read.data, read.auth, sent, hidden, logging);
    let answered = match hooked.await {
        Ok(answered) => answered,
        Err(error) => {
            let failure = LlmApiFailure::from(error);
            let data = read.data.clone();
            let response = read_failed(state, failure, data, read.auth, &read.logging).await;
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
fn full_reply(
    outcome: &ProviderOutcome,
    answered_at: DateTime<FixedOffset>,
) -> Result<FullReply, ResponseRewriteError> {
    let mut logged: Json = match &outcome.body {
        ProviderBody::Response(response) => transcode(response)?,
        // LiteLLM's logging recognizes no DeleteResponseResult, so it builds no standard payload for one
        ProviderBody::Delete(_) => Json::Null,
        ProviderBody::InputItems(items) => items.clone(),
    };
    if let Json::Object(fields) = &mut logged {
        fields.insert(String::from("_hidden_params"), transcode(&outcome.hidden)?);
    }
    let result = match &outcome.body {
        ProviderBody::Response(_) => SuccessResult::Typed(logged),
        ProviderBody::Delete(_) | ProviderBody::InputItems(_) => SuccessResult::Other(logged),
    };
    Ok(FullReply {
        result,
        answered_at,
    })
}
