use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use super::answer::{AnswerRequest, CalledRequest, RequestLog};
use super::attempt::events::combine;
use super::handler::{CreateState, request_tool_calls};
use crate::app::inference::router_routing::failure::stream_failure;
use crate::auth::auth_identity::AuthContext;
use crate::cache_settings_read::route::stored_cipher;
use crate::state::ServerState;
use axum::http::HeaderMap;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::response_synthetic_events::{
    // ast-grep-ignore: no-long-names - reuse the B915 builder under a short alias
    builder::build_synthetic_response_events as synthetic_events,
    error::SyntheticEventsError,
};
use betterlite_core::api::responses_create_http::service::{CreateLive, CreateSynthetic};
use betterlite_core::api::responses_id_security::{
    ResponsesIdSecurity, error::ResponsesIdSecurityError,
};
use betterlite_core::api::responses_stream_driver::source::PrefetchedSource;
use betterlite_core::api::responses_stream_driver::source::SourceFailure;
use betterlite_core::api::responses_stream_events::ResponsesStreamBaseState;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_event_records::records::{
    GenericEvent, ResponsesAPIStreamingResponse,
};
use betterlite_openai::response_events::event_decode::{
    DecodedStreamResponse, EventClass, KnownClass, ResponseEventDecodeError, decode_response_event,
};
use betterlite_openai::volcengine_responses::error::VolcengineResponsesError;
use betterlite_openai::volcengine_responses::stream::decode_stream_event;
use betterlite_openai::xai_responses::{restate_stream_event, restates_terminal_event};
use betterlite_redact::secret::Redactor;
use betterlite_secrets::secret_codec::{NonceSource, diagnostics::SecretDiagnostics};
use betterlite_tokenizer::count::Counter;
use futures_util::{StreamExt as _, stream::BoxStream};
use indexmap::IndexMap;

pub(super) mod cache;
mod cost;
mod estimate;
mod failure;
mod state;
mod success;
use self::cost::StreamCost;
use self::failure::log_failure;
use self::state::stream_state;
use self::success::log_terminal;

use crate::data_generator_select::GeneratorInput;
use crate::first_byte_sse::ProducedResponse;
use crate::messages_first_chunk::answer::first_chunk_answer;
use crate::shared_stream::call::StreamAbort;
use crate::shared_stream::sse::Emitted;
use crate::sse_data_generator::types::{
    FailureKind, FailureParam, FailureType, StreamFailure, StreamSource,
};
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};

const CLIENT_MODEL_KEY: &str = "_litellm_client_requested_model";

// what the generator reads per stream: the caller, whose key the stream hooks get, and the logging object its cleanup works on
pub(crate) struct StreamCall {
    pub(crate) context: Option<AuthContext>,
    pub(crate) logging: Arc<Mutex<LoggingState>>,
}

pub(super) async fn answer(
    live: CreateLive,
    state: &CreateState,
    request: &AnswerRequest<'_>,
    called: &CalledRequest,
) -> ProducedResponse {
    let server = Arc::clone(&state.server);
    let context = request.context.cloned();
    let counter = request.counter.cloned();
    let items = events(live, server, context, counter, called.log.clone());
    let mut request_data: BTreeMap<String, JsonValue> = called
        .hooked
        .data
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    // the streaming iterator's model restamp reads the pre-alias client model from here
    if let Some(model) = request.client_model.filter(|model| !model.is_empty()) {
        request_data.insert(CLIENT_MODEL_KEY.to_owned(), JsonValue::from(model));
    }
    let emitted = state
        .generator
        .generate(GeneratorInput {
            response: StreamSource {
                items,
                hidden: IndexMap::new(),
                snapshot: None,
            },
            key: StreamCall {
                context: request.context.cloned(),
                logging: Arc::clone(&called.log.state),
            },
            request_data,
            request: None,
            responses_stream_errors: true,
        })
        .map(|item| {
            item.map(Emitted::Frame).map_err(|error| StreamAbort {
                status: 500,
                detail: error.to_string(),
            })
        })
        .boxed();
    first_chunk_answer(emitted, HeaderMap::new(), None, false).await
}

fn events(
    live: CreateLive,
    server: Arc<ServerState>,
    context: Option<AuthContext>,
    counter: Option<Arc<Counter>>,
    mut log: RequestLog,
) -> BoxStream<'static, Result<StreamItem, StreamFailure>> {
    let CreateLive { setup, mut source } = live;
    let source_key = context
        .as_ref()
        .and_then(|caller| caller.principal.source_key.0.as_ref());
    let tool_calls = request_tool_calls(&server, source_key);
    let mut cost = StreamCost::new(&server, &setup, counter, tool_calls);
    async_stream::stream! {
        let mut state = stream_state(&setup, server.shared.http.tracker.clone());
        let cipher = stored_cipher(server.config.general_settings.cipher.clone());
        let policy = ResponsesIdSecurity { settings: &server.config.sections.responses_id_security, cipher: &cipher, limits: ApiLimits::default() };
        let mut rewritten = BTreeMap::new();
        let mut terminal = false;
        let mut broken = None;
        while let Some(payload) = source.next_payload().await {
            let bytes = match payload {
                Ok(bytes) => bytes,
                // the iterator stops cleanly on a read or protocol error once a terminal event came in
                Err(error) => { broken = match error { SourceFailure::Transport(transport) if terminal && transport.is_transport() => None, SourceFailure::Transport(transport) => Some(transport.message), SourceFailure::Decode(text) => Some(text) }; break; }
            };
            if bytes == b"[DONE]" { break; }
            let (whole, hidden) = cost.adopt(&mut log, &mut state).await;
            if whole {
                let full = log.complete_backup(&bytes, &hidden, &policy, context.as_ref());
                yield full.map(|body| StreamItem::Chunk(StreamChunk { body, kind: ChunkKind::Event, hidden }))
                    .map_err(|error| stream_failure(error.to_string()));
                return;
            }
            let (mut fields, event_terminal) = match provider_event(&bytes, state.custom_llm_provider.as_deref().unwrap_or_default()) {
                Ok(decoded) => decoded,
                Err(error) => { broken = Some(error.to_string()); break; }
            };
            terminal |= event_terminal;
            // The cache needs the provider's ID, before this caller's response ID policy runs.
            let completed = cost.stamp(&mut fields, &mut state).await;
            let mut body = match protect(fields, &policy, context.as_ref(), &mut rewritten) {
                Ok(body) => body,
                Err(error) => { broken = Some(error.to_string()); break; }
            };
            if let Some(event) = completed {
                log_terminal(&log, &mut state, event, &rewritten, &server.executor.redactor).await;
                if let Some(Json::Object(response)) = body.get_mut("response")
                    && let Some(Json::Object(usage)) = response.get_mut("usage")
                    && let Err(error) = combine(usage, &log.attempts.state.lock().await.usage)
                { broken = Some(error.to_string()); break; }
            }
            yield Ok(StreamItem::Chunk(StreamChunk { body, kind: ChunkKind::Event, hidden }));
        }
        if broken.is_none() && !terminal { broken = Some(String::from("Responses stream ended before a terminal event")); }
        // _handle_failure runs on any error the iterator raises, after the terminal event too
        if let Some(message) = broken { yield Err(logged_failure(&log, &mut state, message, &server.executor.redactor).await); }
    }.boxed()
}

async fn logged_failure(
    log: &RequestLog,
    state: &mut ResponsesStreamBaseState,
    message: String,
    redactor: &Redactor,
) -> StreamFailure {
    if let Some(failure) = log.attempts.state.lock().await.failure.take() {
        return failure;
    }
    log_failure(log, state, &message, redactor).await;
    StreamFailure {
        message,
        error_type: FailureType::Missing,
        param: FailureParam::Null,
        status_code: Some(500),
        code: None,
        body: None,
        kind: FailureKind::Other,
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum EventError {
    #[error(transparent)]
    Decode(#[from] ResponseEventDecodeError),
    #[error(transparent)]
    Rewrite(#[from] ResponseRewriteError),
    #[error(transparent)]
    Security(#[from] ResponsesIdSecurityError),
    #[error(transparent)]
    Raw(#[from] serde_json::Error),
    #[error(transparent)]
    Volcengine(#[from] VolcengineResponsesError),
}

fn protect<N, D>(
    mut body: IndexMap<String, Json>,
    policy: &ResponsesIdSecurity<'_, N, D>,
    context: Option<&AuthContext>,
    rewritten: &mut BTreeMap<String, String>,
) -> Result<IndexMap<String, Json>, EventError>
where
    N: NonceSource,
    D: SecretDiagnostics,
{
    if let Some(auth) = context {
        let kind = match body.shift_remove("type") {
            Some(Json::Text(name)) => name,
            None
            | Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            ) => String::new(),
        };
        let mut record = ResponsesAPIStreamingResponse::Generic(GenericEvent {
            r#type: kind,
            extra: body.into_iter().collect(),
        });
        policy.rewrite_stream_chunk(
            Some("/v1/responses"),
            &mut record,
            &auth.principal,
            rewritten,
        )?;
        body = transcode(&record)?;
    }
    Ok(body)
}

pub(super) async fn synthetic(
    mut value: CreateSynthetic,
) -> Result<CreateLive, SyntheticEventsError> {
    let events = synthetic_events(&mut value.response, None::<&StreamCost>, 5).await?;
    let items = events
        .iter()
        .map(|event| {
            serde_json::to_vec(event).map_err(|error| SourceFailure::Decode(error.to_string()))
        })
        .collect();
    Ok(CreateLive {
        setup: value.setup,
        source: Box::new(PrefetchedSource::new(items)),
    })
}

// Volcengine's config decodes its own events and fills the fields one omits, so its record is what LiteLLM sends
fn provider_event(
    bytes: &[u8],
    provider: &str,
) -> Result<(IndexMap<String, Json>, bool), EventError> {
    let volcengine = provider == "volcengine";
    let decoded = if volcengine {
        decode_stream_event(bytes)?
    } else {
        decode_response_event(bytes)?
    };
    let error_event = decoded.class() == EventClass::Known(KnownClass::Error);
    // LiteLLM re-serializes a provider event without the fields it never set; only the error code is coalesced.
    let mut body = match decoded {
        DecodedStreamResponse::Known { record, .. } if error_event || volcengine => {
            transcode(&record)?
        }
        DecodedStreamResponse::Known { .. } => {
            serde_json::from_slice::<IndexMap<String, Json>>(bytes)?
        }
        DecodedStreamResponse::Generic(record) => transcode(&record)?,
        DecodedStreamResponse::Lax { fields, .. } => fields,
    };
    let terminal = restates_terminal_event(body.get("type"));
    restate_stream_event(provider, terminal, &mut body)?;
    Ok((body, terminal))
}
