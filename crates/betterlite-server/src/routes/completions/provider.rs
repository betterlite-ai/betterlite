use std::mem;
use std::sync::{Arc, PoisonError};

use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::CallResult;
use betterlite_core::operation::text_completion::TextCompletionResult;
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::completion_chat_bridge::CompletionEndpoint;
use betterlite_openai::completion_chat_bridge::answer::text_answer_body;
use betterlite_openai::text_completion_request::CompletionRequest;
use betterlite_sdk::router_call_contract::error::GenericError;
use opentelemetry::Context;

use super::answer::{OwnReply, Source};
use super::cached::{self, cached_call};
use super::error::{FailureAnswer, failure_answer};
use super::routed::TextStep;
use super::stepped::{prompt, with_text_defaults};
use super::{CompletionState, completion_state, dispatch_operation};

use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::router_calls::text_executors::{Answer, Output, ProviderCall, failed};
use crate::pre_call::rewrites::resolve_call_id;
use crate::routes::chat::call_hooks::{CallFailure, dispatch_call};
use crate::state::ServerState;

impl ProviderCall<'_> {
    pub(crate) async fn complete(mut self) -> Result<Answer, GenericError> {
        let request = prompt(mem::take(&mut self.fields), &self.row)?;
        let context = Context::current();
        let route = self.intake.and_then(|_| context.get::<Arc<TextStep>>());
        let mut state =
            route.map_or_else(|| completion_state(&self.server), |step| step.state.clone());
        state.dispatch = self.attempt_dispatch();
        let kwargs = with_text_defaults(mem::take(&mut self.data), &self.row);
        match route {
            Some(step) => Box::pin(cached_call(&state, request, self, step, &kwargs)).await,
            None => Box::pin(self.execute(&state, request, None, None)).await,
        }
    }

    pub(super) async fn execute(
        self,
        state: &CompletionState,
        request: CompletionRequest,
        route: Option<&TextStep>,
        attempt: Option<Box<CacheAttempt>>,
    ) -> Result<Answer, GenericError> {
        let id = resolve_call_id(self.intake.map(|sent| sent.id.as_str()));
        let endpoint = state.execution.endpoint(&self.row);
        let exits = route.and_then(|step| step.exits.clone());
        let logging = self.request.logging.as_ref().map(|handle| &handle.state);
        let inputs = (id.as_str(), logging.cloned());
        let operation = dispatch_operation(state, request, &self.row, inputs, exits);
        let outcome = dispatch_call(&state.dispatch, operation, &id, None).await;
        answered(self, outcome, endpoint, attempt, route)
    }
}

pub(super) fn full_reply(
    route: Option<&TextStep>,
    deployment: ChatDeployment,
    source: Source,
    body: Json,
) -> Output {
    if let Some(step) = route {
        let reply = OwnReply { deployment, source };
        *step.reply.lock().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(reply));
    }
    Output::Message(body)
}

fn answered(
    call: ProviderCall<'_>,
    outcome: Result<CallResult, CallFailure<DispatchError>>,
    endpoint: CompletionEndpoint,
    attempt: Option<Box<CacheAttempt>>,
    route: Option<&TextStep>,
) -> Result<Answer, GenericError> {
    match outcome {
        Ok(CallResult::TextCompletion(result)) => {
            message(call, result, endpoint, attempt.as_deref(), route)
        }
        Ok(CallResult::TextStream(stream)) => {
            let hidden = call.hidden(&stream.upstream_headers, stream.upstream_time);
            Ok((Output::Stream(cached::storing(stream, attempt)), hidden))
        }
        Err(CallFailure::Call(error)) => {
            let raised = failure_answer(error);
            let failure = call.provider_error(raised.status, &raised.message);
            if let Some(step) = route {
                *step.failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(raised);
            }
            Err(failure)
        }
        Err(CallFailure::Hook(error)) => Err(failed(500, &error.to_string())),
        Ok(_) => Err(failed(500, "expected a text completion")),
    }
}

fn message(
    call: ProviderCall<'_>,
    mut result: TextCompletionResult,
    endpoint: CompletionEndpoint,
    attempt: Option<&CacheAttempt>,
    route: Option<&TextStep>,
) -> Result<Answer, GenericError> {
    result.response.extra.remove("_hidden_params");
    cached::store_completion(attempt, &result);
    let hidden = call.hidden(&result.upstream_headers, result.upstream_time);
    let (body, source) = match endpoint {
        CompletionEndpoint::Text => (converted(&result.response)?, Source::Text),
        CompletionEndpoint::Chat => {
            let bytes = text_answer_body(&result.response)
                .map_err(|error| failed(error.status, &error.message))?;
            let value =
                serde_json::from_slice(&bytes).map_err(|error| failed(500, &error.to_string()))?;
            (value, Source::Chat(result.upstream_headers))
        }
    };
    Ok((full_reply(route, call.row, source, body), hidden))
}

pub(super) fn not_found(state: &ServerState, missing: ProxyModelNotFoundError) -> FailureAnswer {
    let redactor = &state.executor.redactor;
    let detail = redactor.redact_internal_details(&missing.detail.error);
    let status = ProxyModelNotFoundError::STATUS.as_u16();
    FailureAnswer {
        status,
        error_type: Some(String::from("None")),
        param: Some(String::from("None")),
        message: format!("{status}: {{'error': '{detail}'}}"),
    }
}
