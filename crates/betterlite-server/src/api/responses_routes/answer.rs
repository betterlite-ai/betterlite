use super::attempt::{Attempts, events::combine};
use super::blocked::hook_answer;
use super::chat::BridgedReply;
use super::handler::deployment_hidden;
use super::stream::cache::StreamWrite;
use super::{handler::CreateState, stream};
use crate::api::anthropic_messages_routes::restamp;
use crate::api::responses_read_routes::{
    error::{denial_response, failure_response, internal},
    processor::ProviderFailure,
};
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::success_logging::{FullReply, SuccessExit};
use crate::auth::auth_identity::AuthContext;
use crate::first_byte_sse::ProducedResponse;
use crate::routes::chat::call_hooks::Hooked;
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem, serialize::serialize_chunk};
use axum::http::HeaderMap;
use axum::{
    Json,
    response::{IntoResponse as _, Response},
};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::responses_id_security::ResponsesIdSecurity;
use betterlite_core::operation::responses::ResponsesResult;
use betterlite_logging::logging_failure::FailureClock as _;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json as LogValue;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object;
use betterlite_router::chat_stream_fallback::usage::UsageError;
use betterlite_secrets::secret_codec::{NonceSource, diagnostics::SecretDiagnostics};
use betterlite_tokenizer::count::Counter;
use chrono::{DateTime, FixedOffset};
use serde_json::value::RawValue;
use std::sync::{Arc, Mutex, PoisonError};

pub(super) struct AnswerRequest<'request> {
    pub(super) context: Option<&'request AuthContext>,
    pub(super) background: bool,
    pub(super) client_model: Option<&'request str>,
    pub(super) counter: Option<&'request Arc<Counter>>,
    pub(super) deployment: &'request ChatDeployment,
}

// the request's logging state after the call, B10346's and B10353's exits that log on it, what a bridged call answered, and the cache write a stream miss ends with
#[derive(Clone)]
pub(super) struct RequestLog {
    pub(super) attempts: Arc<Attempts>,
    pub(super) state: Arc<Mutex<LoggingState>>,
    pub(super) exit: SuccessExit,
    pub(super) failure: Arc<FailureExit>,
    pub(super) bridged: BridgedReply,
    pub(super) cache: Option<Arc<StreamWrite>>,
}

// a served call: its success log, B8803's hooks over the request data, the headers the hooks add to the answer, and a cache hit's key
pub(super) struct CalledRequest {
    pub(super) log: RequestLog,
    pub(super) hooked: Hooked,
    pub(super) headers: HeaderMap,
    pub(super) cache_key: Option<String>,
}

pub(super) async fn answer(
    state: &CreateState,
    created: ResponsesResult,
    request: &AnswerRequest<'_>,
    hidden: &Object,
    called: &mut CalledRequest,
) -> ProducedResponse {
    let live = match created {
        ResponsesResult::Responses(mut stamped) => {
            let reply = hooked_reply(state, &mut stamped.response, request, hidden, called).await;
            let plain = reply.map_or_else(|failure| *failure, |body| Json(body).into_response());
            return ProducedResponse::Plain(plain);
        }
        ResponsesResult::Chat(_) => {
            return ProducedResponse::Plain(internal("unexpected unadapted chat response"));
        }
        ResponsesResult::Raw(raw) => {
            let data = &called.hooked.data;
            let plain = raw_answer(raw, hidden, data, request.client_model);
            return ProducedResponse::Plain(plain);
        }
        ResponsesResult::Live(live) => *live,
        ResponsesResult::Synthetic(value) => match stream::synthetic(*value).await {
            Ok(live) => live,
            Err(error) => return ProducedResponse::Plain(internal(&error.to_string())),
        },
    };
    // the headers hook answers before the stream's body starts
    let hooked = &called.hooked;
    let headers = &mut called.headers;
    hooked.hooks.stream_headers(&hooked.data, headers).await;
    stream::answer(live, state, request, called).await
}

impl RequestLog {
    // LiteLLM's inner acompletion claims the request's log with its chat answer first, so the outer exit then logs nothing
    pub(super) fn log_bridged(&self) -> bool {
        let Some(chat) = self.take_bridged() else {
            return false;
        };
        self.log_stream_reply(chat, Some(false));
        true
    }

    fn log_stream_reply(&self, reply: FullReply, cache_hit: Option<bool>) {
        let parked = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .park_assembled(reply.result.response().clone(), cache_hit);
        if !parked {
            self.exit.log_full_reply(&self.state, reply);
        }
    }

    // the wrapper's exit logs the call's own ResponsesAPIResponse, or a bridged call's chat answer, before the route restamps or encrypts it
    fn full_reply(
        &self,
        response: &ResponsesApiResponse,
        hidden: &Object,
        deployment: &ChatDeployment,
        answered_at: DateTime<FixedOffset>,
    ) -> Result<FullReply, ResponseRewriteError> {
        if let Some(chat) = self.take_bridged() {
            return Ok(chat);
        }
        let mut logged: JsonObject = transcode(response)?;
        let mut params: JsonObject = transcode(hidden)?;
        // the router stamps the picked deployment on its answer; this route picks it itself, so it fills what the answer lacks
        deployment_hidden(&mut params, deployment);
        // only the logged copy carries the hidden params; the client body stays unchanged
        logged.insert("_hidden_params".to_owned(), LogValue::Object(params));
        Ok(FullReply {
            result: SuccessResult::Typed(LogValue::Object(logged)),
            answered_at,
        })
    }

    pub(super) async fn combine_usage(&self, body: &mut JsonObject) -> Result<(), UsageError> {
        if let Some(LogValue::Object(response)) = body.get_mut("response")
            && let Some(LogValue::Object(usage)) = response.get_mut("usage")
        {
            combine(usage, &self.attempts.state.lock().await.usage)?;
        }
        Ok(())
    }

    pub(super) fn complete_backup<N, D>(
        &self,
        bytes: &[u8],
        hidden: JsonObject,
        policy: &ResponsesIdSecurity<'_, N, D>,
        context: Option<&AuthContext>,
    ) -> Result<StreamItem, stream::EventError>
    where
        N: NonceSource,
        D: SecretDiagnostics,
    {
        #[derive(serde::Deserialize)]
        struct Completed {
            response: JsonObject,
        }
        let mut response = serde_json::from_slice(bytes)?;
        let answered = self.failure.runtime.clock.now();
        let params: Object = transcode(&hidden)?;
        let reply = self.full_reply(&response, &params, answered)?;
        self.log_stream_reply(reply, params.get("cache_hit").and_then(JsonValue::as_bool));
        if let Some(auth) = context {
            policy.encrypt_response(&mut response, &auth.principal)?;
        }
        // Select the serializer's nested Responses model rules, then emit the model on its own.
        let event = LogValue::Text("response.completed".to_owned());
        let mut chunk = StreamChunk {
            body: JsonObject::from([
                ("type".to_owned(), event),
                ("response".to_owned(), transcode(&response)?),
            ]),
            kind: ChunkKind::Event,
            hidden,
        };
        chunk.body = serde_json::from_str::<Completed>(&serialize_chunk(&chunk))?.response;
        Ok(StreamItem::Chunk(chunk))
    }

    fn take_bridged(&self) -> Option<FullReply> {
        self.bridged
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

// post_call_success_hook gets the typed body as JSON and its answer is the one sent; a deferring request logs only after it
async fn hooked_reply(
    state: &CreateState,
    response: &mut ResponsesApiResponse,
    request: &AnswerRequest<'_>,
    hidden: &Object,
    called: &mut CalledRequest,
) -> Result<JsonValue, Box<Response>> {
    let CalledRequest {
        log,
        hooked,
        headers,
        ..
    } = called;
    let reply = log
        .full_reply(response, hidden, request.deployment, hooked.answered_at)
        .map_err(|error| Box::new(internal(&error.to_string())))?;
    let post_call = async {
        let body = plain_body(state, response, request, hidden, &hooked.data)?;
        let answered = hooked.post_call(body, headers).await;
        answered.map_err(|error| Box::new(hook_answer(error, false)))
    };
    log.exit.log_around_hook(&log.state, reply, post_call).await
}

// The typed body keeps LiteLLM's order: the background check, then the model restamp, then the policy
fn plain_body(
    state: &CreateState,
    response: &mut ResponsesApiResponse,
    request: &AnswerRequest<'_>,
    hidden: &Object,
    request_data: &Object,
) -> Result<JsonValue, Box<Response>> {
    if request.background && matches!(response.status.as_deref(), Some("queued" | "in_progress")) {
        let missing = format!("No module named '{}{}'", "litellm_", "enterprise");
        let failure = ProviderFailure::status(500, missing);
        return Err(Box::new(failure_response(&failure, None)));
    }
    override_response_model(response, hidden, request_data, request.client_model);
    if let Some(caller) = request.context
        && let Err(error) = state.read.policy.encrypt(response, &caller.principal)
    {
        let denied = denial_response(error.to_string(), error.status_code(), None);
        return Err(Box::new(denied));
    }
    transcode(&*response).map_err(|error| Box::new(internal(&error.to_string())))
}

// _override_openai_response_model for the typed body: the skip rules run, then the attribute is replaced
fn override_response_model(
    response: &mut ResponsesApiResponse,
    hidden: &Object,
    request_data: &Object,
    client_model: Option<&str>,
) {
    let provider_model = response.model.take();
    let mut body = Object::new();
    body.insert(
        "model".to_owned(),
        provider_model
            .clone()
            .map_or(JsonValue::Null, JsonValue::String),
    );
    restamp::override_model(&mut body, hidden, request_data, client_model);
    response.model = match body.remove("model") {
        Some(JsonValue::String(model)) => Some(model),
        Some(_) | None => provider_model,
    };
}

// _override_openai_response_model for a dict body: it rewrites a present model key and nothing else
fn raw_answer(
    raw: Box<RawValue>,
    hidden: &Object,
    request_data: &Object,
    client_model: Option<&str>,
) -> Response {
    let Ok(mut body) = serde_json::from_str::<Object>(raw.get()) else {
        return Json(raw).into_response();
    };
    let before = body.get("model").cloned();
    restamp::override_model(&mut body, hidden, request_data, client_model);
    if body.get("model") == before.as_ref() {
        return Json(raw).into_response();
    }
    Json(body).into_response()
}
