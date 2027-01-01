use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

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
    let mut read = match read_call(state, &completion, output, &call_id) {
        Ok(read) => read,
        Err(response) => return *response,
    };
    let (outcome, reply) = match served(&mut read, operation, &call_id).await {
        Ok(served) => served,
        Err(response) => return *response,
    };
    let response = Box::pin(body_response(&BodyResponse {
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
    .await;
    // the dispatch holds the logging state until every callback returned, so the log goes out once the route is done with it
    if let Some(answered) = reply {
        read.exit.log_full_reply(&read.logging, answered);
    }
    response
}

// one read's self.data and logging_obj, as base_process_llm_request holds them, and the exit its success log goes out on
struct ReadCall<'call> {
    state: &'call ResponsesReadState,
    auth: &'call UserAPIKeyAuth,
    data: JsonMap,
    logging: Arc<Mutex<LoggingState>>,
    exit: SuccessExit,
}

// the authorized data with the litellm_call_id add_litellm_data_to_request writes, which the failure answer reads
fn read_call<'call>(
    state: &'call ResponsesReadState,
    completion: &ProviderCompletion<'call>,
    output: PreCallOutput,
    call_id: &str,
) -> Result<ReadCall<'call>, Box<Response>> {
    let authorized = authorize(state, completion.context, output.data, completion.operation);
    let mut data = authorized.map_err(|error| {
        Box::new(denial_response(
            error.to_string(),
            error.status_code(),
            Some(call_id),
        ))
    })?;
    data.entry(String::from("litellm_call_id"))
        .or_insert_with(|| JsonValue::String(call_id.to_owned()));
    let exit = SuccessExit::for_server(&state.server)
        .map_err(|error| Box::new(internal(&error.to_string())))?;
    Ok(ReadCall {
        state,
        auth: completion.auth,
        data,
        logging: Arc::new(Mutex::new(output.logging)),
        exit,
    })
}

// the deferral flag, the call beside the during-call hook, the spawned status, then the post-call hook; the reply is what the success log sends
async fn served(
    read: &mut ReadCall<'_>,
    operation: ProviderOperation,
    call_id: &str,
) -> Result<(ProviderOutcome, Option<FullReply>), Box<Response>> {
    let state = read.state;
    let auth = read.auth;
    // common_processing_pre_call_logic always sets data["model"], so a read the body names no model for routes with None
    read.data
        .entry(String::from("model"))
        .or_insert(JsonValue::Null);
    // a read never streams
    read.exit.defer_for_guardrails(&read.logging, false).await;
    let kept = OnceLock::new();
    let sent = read.data.clone();
    let call = state.processor.invoke(operation, sent, auth, &read.logging);
    let invoked = answered(call, &read.exit, &kept);
    let call_type = hook_call_type(operation);
    let logs = &state.hooks.logging;
    let called = during_call(logs, auth, call_type, &mut read.data, invoked).await;
    let reply = kept.into_inner();
    let mut outcome = match called {
        Ok(outcome) => outcome,
        Err(failed) => {
            // the gather settled on one error, so the failure hook runs once for it
            let failure = match failed {
                CallFailure::Call(failure) => failure,
                CallFailure::Hook(error) => LlmApiFailure::from(error),
            };
            return Err(refused(read, failure, reply).await);
        }
    };
    state.hooks.succeeded(call_id);
    match post_call(read, &outcome.body, &mut outcome.hidden).await {
        Ok(hooked) => outcome.body = hooked,
        Err(failure) => return Err(refused(read, failure, reply).await),
    }
    Ok((outcome, reply))
}

// the routed call; wrapper_async keeps the provider's answer for the success log, stamped when it answered
async fn answered<Call>(
    call: Call,
    exit: &SuccessExit,
    kept: &OnceLock<FullReply>,
) -> Result<ProviderOutcome, LlmApiFailure>
where
    Call: Future<Output = Result<ProviderOutcome, LlmApiFailure>>,
{
    let outcome = call.await?;
    let reply = full_reply(&outcome, exit.handler.clock.now())
        .map_err(|error| LlmApiFailure::from((500_u16, JsonValue::String(error.to_string()))))?;
    drop(kept.set(reply));
    Ok(outcome)
}

// the failure answer; an answer the provider gave still logs after it, unless a post_call guardrail deferred the log
async fn refused(
    read: &ReadCall<'_>,
    failure: LlmApiFailure,
    reply: Option<FullReply>,
) -> Box<Response> {
    let held = read.logging.lock().unwrap_or_else(PoisonError::into_inner);
    let deferred = held.deferred.defer_async_logging;
    drop(held);
    let data = read.data.clone();
    let response = read_failed(read.state, failure, data, read.auth, &read.logging).await;
    if !deferred && let Some(answered) = reply {
        read.exit.log_full_reply(&read.logging, answered);
    }
    Box::new(response)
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

// post_call_success_hook's answer is the body the route then overrides and encrypts; what it raises answers through the route step
async fn post_call(
    read: &mut ReadCall<'_>,
    body: &ProviderBody,
    hidden: &mut JsonMap,
) -> Result<ProviderBody, LlmApiFailure> {
    let sent = provider_json(body)
        .map_err(|error| LlmApiFailure::from((500_u16, JsonValue::String(error.to_string()))))?;
    let logging = Some(Arc::as_ref(&read.logging));
    let hooks = &read.state.hooks;
    let hooked = hooks.post_success(&mut read.data, read.auth, sent, hidden, logging);
    let answered = hooked.await?;
    let reparsed = match body {
        ProviderBody::Response(_) => transcode(&answered).map(ProviderBody::Response),
        ProviderBody::Delete(_) => transcode(&answered).map(ProviderBody::Delete),
        ProviderBody::InputItems(_) => transcode(&answered).map(ProviderBody::InputItems),
    };
    reparsed.map_err(|error| LlmApiFailure::from((500_u16, JsonValue::String(error.to_string()))))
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
        // the success handler builds no standard payload for a delete's result, and callbacks still get it
        ProviderBody::Delete(result) => transcode(result)?,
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
