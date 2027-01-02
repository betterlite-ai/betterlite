use std::sync::{Arc, Mutex, PoisonError};

use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_logging::payload::response::record_served_output_texts;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::authorize::authorize;
use super::{BodyResponse, ProviderCompletion, body_response};
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::responses_read_routes::error::internal;
use crate::api::responses_read_routes::processor::{
    ProviderBody, ProviderOperation, ProviderOutcome, ServerProcessor,
};
use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::app::inference::handler_hooks::logging::{RequestLog, deferred, snapshot};
use crate::app::inference::handler_hooks::settlement::{SettleGuard, settle_guard};
use crate::app::inference::handler_hooks::with_hidden;
use crate::app::inference::success_logging::{FullReply, SuccessExit};
use crate::pre_call::step_port::PreCallOutput;
use crate::routes::chat::call_hooks::{CallFailure, RouteHooks};

pub(super) async fn finish_provider(
    state: &ResponsesReadState,
    completion: ProviderCompletion<'_>,
    output: PreCallOutput,
) -> Response {
    let operation = completion.operation;
    let call_id = output.logging.litellm_call_id.clone();
    let mut read = match read_call(state, &completion, output, &call_id).await {
        Ok(read) => read,
        Err(response) => return *response,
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
        logging: &read.logging.state,
    }))
    .await
}

struct Pending {
    exit: SuccessExit,
    logging: Arc<Mutex<LoggingState>>,
    reply: Option<FullReply>,
    armed: bool,
}

impl Drop for Pending {
    fn drop(&mut self) {
        if let (true, Some(reply)) = (self.armed, self.reply.take()) {
            self.exit.log_full_reply(&self.logging, reply);
        }
    }
}

struct ReadCall<'call> {
    state: &'call ResponsesReadState,
    auth: &'call UserAPIKeyAuth,
    data: JsonMap,
    logging: RequestLog,
    pending: Pending,
    settle: SettleGuard,
}

impl ReadCall<'_> {
    // The copy logs at once, so no callback holds the state the route still reads for its headers.
    fn log_success(&mut self) {
        let Some(reply) = self.pending.reply.take() else {
            return;
        };
        let callbacks = Arc::clone(&self.pending.exit.handler);
        let Some(copy) = snapshot(callbacks, &self.logging.state, &self.state.server.redactor)
        else {
            tracing::error!("could not isolate the read's success log");
            return;
        };
        self.pending.exit.log_full_reply(&copy, reply);
    }
}

async fn read_call<'call>(
    state: &'call ResponsesReadState,
    completion: &ProviderCompletion<'call>,
    mut output: PreCallOutput,
    call_id: &str,
) -> Result<ReadCall<'call>, Box<Response>> {
    let settle = settle_guard(&state.server, call_id, completion.auth);
    let exit = SuccessExit::for_server(&state.server)
        .map_err(|error| Box::new(internal(&error.to_string())))?;
    // Reads never stream, and a forwarded stream flag would disable the failure markers.
    output.logging.stream = Some(false);
    let logging = Arc::new(Mutex::new(output.logging));
    let mut data = output.data;
    data.entry(String::from("litellm_call_id"))
        .or_insert_with(|| JsonValue::String(call_id.to_owned()));
    if let Err(error) = authorize(state, completion.context, &mut data, completion.operation) {
        let denied = state
            .processor
            .denied(error, data, completion.auth, logging);
        return Err(Box::new(denied.await));
    }
    data.entry(String::from("model")).or_insert(JsonValue::Null);
    exit.defer_for_guardrails(&logging, false).await;
    Ok(ReadCall {
        state,
        auth: completion.auth,
        data,
        pending: Pending {
            exit,
            logging: Arc::clone(&logging),
            reply: None,
            armed: !deferred(&logging),
        },
        logging: RequestLog::from(logging),
        settle,
    })
}

async fn served(
    read: &mut ReadCall<'_>,
    operation: ProviderOperation,
    call_id: &str,
) -> Result<ProviderOutcome, Box<Response>> {
    let state = read.state;
    let auth = read.auth;
    let processor = &state.processor;
    let call = processor.invoke(operation, read.data.clone(), auth, &read.logging.state);
    let invoked = async {
        let outcome = call.await?;
        capture_reply(&mut read.pending, &outcome).map_err(|error| {
            LlmApiFailure::from((500_u16, JsonValue::String(error.to_string())))
        })?;
        Ok::<ProviderOutcome, LlmApiFailure>(outcome)
    };
    let call_type = match operation {
        ProviderOperation::InputItems => HookCallType::Known(CallType::AlistInputItems),
        ProviderOperation::Get | ProviderOperation::Delete | ProviderOperation::Cancel => {
            HookCallType::Unlisted(<&'static str>::from(operation.route_type()))
        }
    };
    let logs = &state.hooks.logging;
    let called = RouteHooks::during_call(logs, auth, call_type, &mut read.data, invoked).await;
    let mut outcome = match called {
        Ok(outcome) => outcome,
        Err(CallFailure::Call(failure)) => return Err(refused(read, failure).await),
        Err(CallFailure::Hook(hook)) => {
            let (log, exit) = (&mut read.logging, &read.pending.exit);
            if read.pending.reply.is_none() && !log.after_cancel(exit, &state.server).await {
                return Err(Box::new(internal("could not isolate the cancelled read")));
            }
            return Err(refused(read, LlmApiFailure::from(hook)).await);
        }
    };
    state.hooks.succeeded(call_id);
    match post_call(read, &outcome.body, &mut outcome.hidden).await {
        Ok(hooked) => outcome.body = hooked,
        Err(failure) => return Err(refused(read, failure).await),
    }
    read.log_success();
    read.settle.settled = true;
    Ok(outcome)
}

async fn refused(read: &mut ReadCall<'_>, failure: LlmApiFailure) -> Box<Response> {
    if read.pending.armed {
        read.log_success();
    }
    let server = &read.state.server;
    let data = read.data.clone();
    let response =
        ServerProcessor::failed(server, failure, data, read.auth, Some(&read.logging)).await;
    read.settle.settled = true;
    Box::new(response)
}

async fn post_call(
    read: &mut ReadCall<'_>,
    body: &ProviderBody,
    hidden: &mut JsonMap,
) -> Result<ProviderBody, LlmApiFailure> {
    let sent = provider_json(body)
        .map_err(|error| LlmApiFailure::from((500_u16, JsonValue::String(error.to_string()))))?;
    let logging = Arc::as_ref(&read.logging.state);
    let hooks = &read.state.hooks;
    let hooked = hooks.post_success(&mut read.data, read.auth, (sent, hidden), Some(logging));
    let answered = hooked.await?;
    let mut held = logging.lock().unwrap_or_else(PoisonError::into_inner);
    record_served_output_texts(&mut held, served_text(&answered));
    drop(held);
    let reparsed = match body {
        ProviderBody::Response(_) => transcode(&answered).map(ProviderBody::Response),
        ProviderBody::Delete(_) => transcode(&answered).map(ProviderBody::Delete),
        ProviderBody::InputItems(_) => transcode(&answered).map(ProviderBody::InputItems),
    };
    reparsed.map_err(|error| LlmApiFailure::from((500_u16, JsonValue::String(error.to_string()))))
}

// served_output_texts: nothing unless every item and block validates as LiteLLM's _ResponsesResponse
fn served_text(answered: &JsonValue) -> Option<Vec<Option<String>>> {
    let mut texts = Vec::new();
    for item in answered.get("output")?.as_array()? {
        let message = item.get("type")?.as_str()? == "message";
        let blocks = match item.get("content") {
            Some(content) => content.as_array()?.as_slice(),
            None => &[],
        };
        for block in blocks {
            let output_text = block.get("type")?.as_str()? == "output_text";
            let text = match block.get("text") {
                None | Some(JsonValue::Null) => None,
                Some(value) => Some(value.as_str()?),
            };
            texts.extend(text.filter(|_| message && output_text));
        }
    }
    let response = answered.get("object")?.as_str()? == "response";
    (response && !texts.is_empty()).then(|| vec![Some(texts.concat())])
}

pub(super) fn provider_json(body: &ProviderBody) -> Result<JsonValue, ResponseRewriteError> {
    match body {
        ProviderBody::Response(response) => transcode(response),
        ProviderBody::Delete(result) => transcode(result),
        ProviderBody::InputItems(items) => transcode(items),
    }
}

fn capture_reply(
    pending: &mut Pending,
    outcome: &ProviderOutcome,
) -> Result<(), ResponseRewriteError> {
    let logged: Json = transcode(&with_hidden(provider_json(&outcome.body)?, &outcome.hidden))?;
    let result = match &outcome.body {
        ProviderBody::Response(_) => SuccessResult::Typed(logged),
        ProviderBody::Delete(_) | ProviderBody::InputItems(_) => SuccessResult::Other(logged),
    };
    pending.reply = Some(FullReply {
        result,
        answered_at: pending.exit.handler.clock.now(),
    });
    Ok(())
}
