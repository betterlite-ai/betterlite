use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use super::answer::{AnswerRequest, CalledRequest, RequestLog};
use super::handler::{CreateState, request_tool_calls};
use crate::app::inference::router_routing::failure::stream_failure;
use crate::auth::auth_identity::AuthContext;
use crate::cache_settings_read::route::stored_cipher;
use crate::state::ServerState;
use axum::http::HeaderMap;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::response_synthetic_events::{
    // ast-grep-ignore: no-long-names - reuse the B915 builder under a short alias
    builder::build_synthetic_response_events as synthetic_events,
    error::SyntheticEventsError,
};
use betterlite_core::api::responses_create_http::service::{CreateLive, CreateSynthetic};
use betterlite_core::api::responses_id_security::ResponsesIdSecurity;
use betterlite_core::api::responses_stream_driver::source::PrefetchedSource;
use betterlite_core::api::responses_stream_driver::source::SourceFailure;
use betterlite_logging::logging_state::LoggingState;
use futures_util::{StreamExt as _, stream::BoxStream};
use indexmap::IndexMap;

pub(super) mod cache;
mod cost;
mod estimate;
mod event;
mod failure;
mod state;
mod success;
use self::cost::StreamCost;
pub(super) use self::event::EventError;
use self::event::{protect, provider_event};
use self::failure::logged_failure;
use self::state::stream_state;
use self::success::{StreamLog, log_terminal};

use crate::app::inference::stream_generator::native::{ArmedStream, NativeLog};
use crate::app::inference::stream_generator::stream_generator;
use crate::app::inference::success_logging::deferred::StreamSuccess;
use crate::data_generator_select::{AsyncDataGenerator as _, GeneratorInput};
use crate::first_byte_sse::ProducedResponse;
use crate::messages_first_chunk::answer::first_chunk_answer;
use crate::pre_call::route_type::RouteType;
use crate::shared_stream::call::StreamAbort;
use crate::shared_stream::sse::Emitted;
use crate::sse_data_generator::types::{StreamFailure, StreamSource};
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
    let request_data = stream_data(request, called);
    let armed = armed_stream(state, request, called, &request_data).await;
    let log = StreamLog {
        request: called.log.clone(),
        parking: armed.as_ref().map(|stream| Arc::clone(&stream.parking)),
    };
    let server = Arc::clone(&state.server);
    let key = &called.hooked.hooks.key;
    let tools = request_tool_calls(&server, Some(key));
    let cost = StreamCost::new(&server, &live.setup, request.counter.cloned(), tools);
    let items = events(live, server, request.context.cloned(), cost, log);
    let input = GeneratorInput {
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
    };
    let emitted = generate(state, input, key, armed).await;
    first_chunk_answer(emitted, HeaderMap::new(), None, false).await
}

// the native success log, parked on the request's logging object until the stream ends
async fn armed_stream(
    state: &CreateState,
    request: &AnswerRequest<'_>,
    called: &CalledRequest,
    request_data: &BTreeMap<String, JsonValue>,
) -> Option<ArmedStream> {
    let native = NativeLog {
        route_type: RouteType::Responses,
        success: Arc::new(StreamSuccess {
            state: Arc::clone(&called.log.state),
            exit: called.log.exit.clone(),
        }),
    };
    let key = &called.hooked.hooks.key;
    native
        .arm(&state.server, request.counter, key, request_data)
        .await
}

fn stream_data(request: &AnswerRequest<'_>, called: &CalledRequest) -> BTreeMap<String, JsonValue> {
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
    request_data
}

async fn generate(
    state: &CreateState,
    input: GeneratorInput<StreamSource, StreamCall>,
    key: &UserAPIKeyAuth,
    armed: Option<ArmedStream>,
) -> BoxStream<'static, Result<Emitted, StreamAbort>> {
    let stream = match armed {
        Some(ArmedStream { parking, cleanup }) => {
            let generator = stream_generator(&state.server, cleanup, Some(parking)).await;
            generator.generate(input.with_key(key.clone()))
        }
        None => state.generator.generate(input),
    };
    stream
        .map(|item| {
            item.map(Emitted::Frame).map_err(|error| StreamAbort {
                status: 500,
                detail: error.to_string(),
            })
        })
        .boxed()
}

fn events(
    live: CreateLive,
    server: Arc<ServerState>,
    context: Option<AuthContext>,
    mut cost: StreamCost,
    mut log: StreamLog,
) -> BoxStream<'static, Result<StreamItem, StreamFailure>> {
    let CreateLive { setup, mut source } = live;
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
            let (whole, hidden) = cost.adopt(&mut log.request, &mut state).await;
            if whole {
                let full = log.request.complete_backup(&bytes, hidden, &policy, context.as_ref());
                yield full.map_err(|error| stream_failure(error.to_string()));
                return;
            }
            // The chat iterator assembles at EOF, before the bridge yields its first done event.
            state.completed_response_logged |= log.parking.is_some() && log.request.log_bridged();
            let (mut fields, event_terminal) = match provider_event(&bytes, &cost.provider) {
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
                if let Err(error) = log.request.combine_usage(&mut body).await { broken = Some(error.to_string()); break; }
            }
            yield Ok(StreamItem::Chunk(StreamChunk { body, kind: ChunkKind::Event, hidden }));
        }
        if broken.is_none() && !terminal { broken = Some(String::from("Responses stream ended before a terminal event")); }
        // _handle_failure runs on any error the iterator raises, after the terminal event too
        if let Some(message) = broken { yield Err(logged_failure(&log.request, &mut state, message, &server.executor.redactor).await); }
    }.boxed()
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
