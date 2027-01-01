use std::mem;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::HeaderMap;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_core::operation::text_completion::TextCompletionRequest;
use betterlite_core::operation::{CallResult, Operation};
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::completion_chat_bridge::CompletionEndpoint;
use betterlite_openai::completion_chat_bridge::answer::text_answer_body;
use betterlite_openai::text_completion_request::CompletionRequest;
use betterlite_sdk::router_call_contract::error::GenericError;
use opentelemetry::Context;

use super::cached;
use super::defaults::{fill, with_text_defaults};
use super::error::{FailureAnswer, failure_answer};
use super::options::parse_input;
use super::routed::TextStep;
use super::{CompletionCalls, CompletionState, StreamExits, completion_state};

use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::response_cache::Found;
use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::response_cache::replay::{AnswerShape, CachedAnswer};
use crate::app::inference::router_calls::text_executors::{Answer, Output, ProviderCall, failed};
use crate::pre_call::rewrites::resolve_call_id;
use crate::routes::chat::call_hooks::{CallFailure, dispatch_call};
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

    pub(crate) async fn complete(&mut self) -> Result<Answer, GenericError> {
        let request = self.prompt()?;
        let context = Context::current();
        let route = context.get::<TextStep>();
        let mut state =
            route.map_or_else(|| completion_state(&self.server), |step| step.state.clone());
        state.dispatch = Arc::new(Dispatch::new(
            vec![self.row.clone()],
            Arc::new(NoRules),
            Arc::new(TracingCallLog),
        ));
        let id = resolve_call_id(self.intake.map(|sent| sent.id.as_str()));
        let endpoint = state.execution.endpoint(&self.row);
        let exits = route.and_then(|step| step.exits.clone());
        let mut attempt = match (route, &self.request.logging) {
            (Some(step), Some(logging)) => {
                let kwargs = with_text_defaults(step.data.clone(), &self.row);
                cached::lookup(&state, &self.row, &kwargs, Arc::clone(&logging.state)).await
            }
            _ => None,
        };
        if let (Some(cache), Some(step)) = (&mut attempt, route)
            && let Found::Hit { answer, cache_key } = cache.found().await
        {
            return self.replay(step, answer, cache_key);
        }
        let logging = self
            .request
            .logging
            .as_ref()
            .map(|handle| Arc::clone(&handle.state));
        let operation = dispatch_operation(&state, request, &self.row, (&id, logging), exits);
        let outcome = dispatch_call(&state.dispatch, operation, &id, None).await;
        answered(outcome, endpoint, attempt)
    }

    fn replay(
        &self,
        step: &TextStep,
        answer: CachedAnswer,
        key: Option<String>,
    ) -> Result<Answer, GenericError> {
        let mut hidden = answer.hidden;
        if let Some(value) = key {
            hidden.insert("cache_key".to_owned(), Json::Text(value));
        }
        let logging = self
            .request
            .logging
            .as_ref()
            .map(|handle| Arc::clone(&handle.state));
        let output = match answer.shape {
            AnswerShape::Body(body) => {
                if let (Some(exit), Some(state)) = (&step.success, &logging) {
                    cached::log_hit(exit, state, hidden.clone(), SuccessResult::Other);
                }
                Output::Message(Json::Object(body))
            }
            AnswerShape::Chunks(chunks) => Output::Stream(cached::replay_stream(
                chunks,
                step.success.clone(),
                logging,
                hidden.clone(),
            )),
            AnswerShape::Events(_) => return Err(failed(500, "unexpected cached Messages events")),
        };
        Ok(Answer {
            output,
            headers: HeaderMap::new(),
            time: Duration::ZERO,
            hidden,
        })
    }
}

fn answered(
    outcome: Result<CallResult, CallFailure<DispatchError>>,
    endpoint: CompletionEndpoint,
    attempt: Option<Box<CacheAttempt>>,
) -> Result<Answer, GenericError> {
    match outcome {
        Ok(CallResult::TextCompletion(result)) => {
            cached::store_completion(attempt.as_deref(), &result);
            let body = match endpoint {
                CompletionEndpoint::Text => converted(&result.response)?,
                CompletionEndpoint::Chat => {
                    let bytes = text_answer_body(&result.response)
                        .map_err(|error| failed(error.status, &error.message))?;
                    serde_json::from_slice(&bytes)
                        .map_err(|error| failed(500, &error.to_string()))?
                }
            };
            Ok(Answer {
                output: Output::Message(body),
                headers: result.upstream_headers,
                time: result.upstream_time,
                hidden: HiddenParams::new(),
            })
        }
        Ok(CallResult::TextStream(mut stream)) => Ok(Answer {
            headers: mem::take(&mut stream.upstream_headers),
            time: stream.upstream_time,
            output: Output::Stream(cached::storing(stream, attempt)),
            hidden: HiddenParams::new(),
        }),
        Err(CallFailure::Call(error)) => {
            let raised = failure_answer(error);
            Err(failed(raised.status, &raised.message))
        }
        Err(CallFailure::Hook(error)) => Err(failed(500, &error.to_string())),
        Ok(_) => Err(failed(500, "expected a text completion")),
    }
}

// the operation a completion request dispatches to, with the provider calls behind it and the step's state an xAI failure posts on
pub(super) fn dispatch_operation(
    state: &CompletionState,
    mut request: CompletionRequest,
    deployment: &ChatDeployment,
    (id, logging): (&str, Option<Arc<Mutex<LoggingState>>>),
    exits: Option<Arc<StreamExits>>,
) -> Operation {
    fill(
        &mut request.passthrough,
        deployment,
        state.execution.endpoint(deployment),
    );
    let calls = Arc::new(CompletionCalls {
        state: Arc::clone(&state.state),
        execution: Arc::clone(&state.execution),
        catalog_keys: Arc::clone(&state.catalog_keys),
        counter: state.counter.clone(),
        anthropic: state.state.anthropic_runtime.runtime.clone(),
        exits,
    });
    let streaming = request.stream == Some(true);
    let operation = TextCompletionRequest {
        call_id: id.to_owned(),
        model_id: deployment.model_id.clone(),
        request: Box::new(request),
        dispatch: Arc::clone(&state.dispatch),
        calls,
        logging,
    };
    if streaming {
        Operation::TextStream(operation)
    } else {
        Operation::TextCompletion(operation)
    }
}

pub(super) async fn direct(
    state: &ServerState,
    model: Option<&str>,
) -> Result<ChatDeployment, FailureAnswer> {
    if let Some(row) = state
        .executor
        .deployments
        .iter()
        .find(|row| Some(row.model_group.as_str()) == model)
    {
        return Ok(row.clone());
    }
    if let Some((name, port)) = model
        .filter(|name| !name.is_empty())
        .zip(state.model_read_through.read_through.as_ref())
    {
        let _refreshed = port.attempt_model(name).await;
    }
    let endpoint = route_endpoint("atext_completion").unwrap_or("atext_completion");
    let missing = ProxyModelNotFoundError::new(endpoint, model.unwrap_or("None"), true);
    Err(not_found(state, missing))
}

pub(super) fn not_found(state: &ServerState, missing: ProxyModelNotFoundError) -> FailureAnswer {
    let detail = state
        .executor
        .redactor
        .redact_internal_details(&missing.detail.error);
    let status = ProxyModelNotFoundError::STATUS.as_u16();
    FailureAnswer {
        status,
        error_type: Some(String::from("None")),
        param: Some(String::from("None")),
        message: format!("{status}: {{'error': '{detail}'}}"),
    }
}
