use betterlite_logging::logging_state::LoggingState;
use std::mem;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::app::inference::router_routing::single::unrouted;
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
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
use super::cached;
use super::error::{FailureAnswer, failure_answer, render, request_failure};
use super::options::parse_input;
use super::routed::TextStep;
use super::stepped::with_text_defaults;
use super::{CompletionState, completion_state, dispatch_operation, execute};

use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::response_cache::Found;
use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::response_cache::replay::{AnswerShape, CachedAnswer};
use crate::app::inference::router_calls::text_executors::{
    Answer, COMPLETION, Output, ProviderCall, failed,
};
use crate::pre_call::rewrites::resolve_call_id;
use crate::routes::chat::call_hooks::{CallFailure, RouteCall, dispatch_call};
use crate::state::ServerState;

impl ProviderCall<'_> {
    fn prompt(&mut self) -> Result<CompletionRequest, GenericError> {
        let mut fields = with_text_defaults(mem::take(&mut self.fields), &self.row);
        let drop = match fields.remove("drop_params") {
            None | Some(JsonValue::Null) => self.row.drop_policy.drop_params.unwrap_or(false),
            Some(JsonValue::Bool(flag)) => flag,
            Some(_other) => return Err(failed(400, "drop_params must be a boolean")),
        };
        let ttl = fields.remove_entry("ttl");
        let body = serde_json::to_vec(&fields).map_err(|error| failed(500, &error.to_string()))?;
        let mut parsed = parse_input(&body, self.row.global_drop_params || drop)
            .map_err(|error| failed(400, &error.to_string()))?;
        parsed.passthrough.extend(ttl);
        Ok(parsed)
    }

    pub(crate) async fn complete(mut self) -> Result<Answer, GenericError> {
        let request = self.prompt()?;
        let context = Context::current();
        let route = self.intake.and_then(|_| context.get::<Arc<TextStep>>());
        let mut state =
            route.map_or_else(|| completion_state(&self.server), |step| step.state.clone());
        state.dispatch = self.attempt_dispatch();
        let id = resolve_call_id(self.intake.map(|sent| sent.id.as_str()));
        let endpoint = state.execution.endpoint(&self.row);
        let exits = route.and_then(|step| step.exits.clone());
        let logging = self.request.logging.as_ref().map(|handle| &handle.state);
        let kwargs = with_text_defaults(mem::take(&mut self.data), &self.row);
        let mut attempt = cached::lookup(&state, &self.row, route.and(logging), &kwargs).await;
        if let (Some(cache), Some(step)) = (&mut attempt, route)
            && let Found::Hit { answer, cache_key } = cache.found().await
        {
            return self.replay(step, answer, cache_key, logging.cloned());
        }
        let inputs = (id.as_str(), logging.cloned());
        let operation = dispatch_operation(&state, request, &self.row, inputs, exits);
        let outcome = dispatch_call(&state.dispatch, operation, &id, None).await;
        answered(self, outcome, endpoint, attempt, route.map(Arc::as_ref))
    }

    fn replay(
        self,
        step: &TextStep,
        answer: CachedAnswer,
        key: Option<String>,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<Answer, GenericError> {
        let mut hidden = answer.hidden;
        if let Some(value) = key {
            hidden.insert("cache_key".to_owned(), Json::Text(value));
        }
        let mut params = self.hidden(&HeaderMap::new(), Duration::ZERO);
        let output = match answer.shape {
            AnswerShape::Body(body) => {
                let source = Source::Cache(hidden.clone());
                full_reply(Some(step), self.row, source, Json::Object(body))
            }
            AnswerShape::Chunks(chunks) => Output::Stream(cached::replay_stream(
                chunks,
                step.success.clone(),
                logging,
                hidden.clone(),
            )),
            AnswerShape::Events(_) => return Err(failed(500, "unexpected cached Messages events")),
        };
        params.extend(hidden);
        Ok((output, params))
    }
}

fn full_reply(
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

pub(super) async fn direct(
    state: &CompletionState,
    body: &[u8],
    path_model: Option<&str>,
    call: RouteCall<'_>,
) -> Response {
    let request = match CompletionRequest::parse(body) {
        Ok(request) => request,
        Err(error) => return request_failure(&error, body, call.id, call.include_call_id),
    };
    let model = path_model.or(request.model.as_deref());
    let server = &state.state;
    let read = server.model_read_through.read_through.as_deref();
    match unrouted(&server.executor.deployments, model, read, COMPLETION).await {
        Ok(row) => Box::pin(execute(state, request, row, call)).await,
        Err(missing) => render(
            &not_found(server, missing),
            Some(call.id),
            call.include_call_id,
        ),
    }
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
