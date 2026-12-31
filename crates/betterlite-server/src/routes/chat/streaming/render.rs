use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_foundry::model_router::is_model_router_call;
use betterlite_http::{error::HttpError, proxy::timed_out};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::stream::SseParser;
use betterlite_provider::stream_frames::reported_usage::Accumulator;
use betterlite_tokenizer::count::Counter;
use futures_util::stream::BoxStream;
use std::sync::Arc;
use std::time::SystemTime;
use std::{io, mem};
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;

use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::chat::ChatStreamAnswer;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::ChatDeployment;
use futures_util::StreamExt as _;

use super::relay::relay_bytes;
use crate::app::inference::chat_stream::{
    CLIENT_MODEL_KEY, ChatStreamError, ChatStreamInput, StreamCaller, chat_stream,
    guardrail_headers,
};
use crate::routes::chat::call_hooks::Hooked;
use crate::routes::chat::failure::internal_failure;
use crate::routes::chat::headers::stream_headers;
use crate::routes::chat::{CallContext, ChatRouteState, PreparedChat, Stepped};
use crate::routes::completions::streaming::chunks::{Origin, first_answer};
use crate::stream_chunks::fallback::{FallbackMeta, fallback_metadata};
use crate::stream_chunks::frames::sse_data_frame;
use crate::stream_chunks::restamp::{RestampInput, restamp_chunk_model};
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};

pub(crate) async fn render_stream(
    answer: ChatStreamAnswer,
    deployment: &ChatDeployment,
    call: &CallContext<'_>,
    state: &ChatRouteState,
    prepared: PreparedChat,
) -> Response {
    let resolved = route_headers(&answer, deployment, call);
    let streamed = StreamAnswer {
        answer,
        headers: resolved,
        deployment,
    };
    Box::pin(render_with_headers(streamed, call, state, prepared)).await
}

// a stream and the headers it answers with, which a routed stream reads from the router's hidden params
pub(crate) struct StreamAnswer<'call> {
    pub(crate) answer: ChatStreamAnswer,
    pub(crate) headers: HeaderMap,
    pub(crate) deployment: &'call ChatDeployment,
}

pub(crate) async fn render_with_headers(
    streamed: StreamAnswer<'_>,
    call: &CallContext<'_>,
    state: &ChatRouteState,
    prepared: PreparedChat,
) -> Response {
    let StreamAnswer {
        answer,
        headers: mut resolved,
        deployment,
    } = streamed;
    let request = prepared.request;
    let (stepped, stream) = (prepared.stepped, prepared.stream);
    let built = match Box::pin(resolved_caller(stepped, stream, &mut resolved)).await {
        Ok(built) => built,
        Err(error) => return internal_failure(&error.to_string(), call, Some(deployment)),
    };
    let executor = Arc::clone(&state.executor);
    let counter = Arc::clone(&state.counter);
    let frames = match built {
        Some(caller) => {
            let input = ChatStreamInput {
                upstream: answer.body,
                upstream_headers: &answer.upstream_headers,
                caller,
                deployment,
                request: &request,
                executor,
                call_id: call.id,
                now: SystemTime::now,
                counter,
            };
            match Box::pin(chat_stream(input)).await {
                Ok(frames) => frames,
                Err(error) => return internal_failure(&error.to_string(), call, Some(deployment)),
            }
        }
        None => relay_bytes(answer, &request, deployment, executor, counter).boxed(),
    };
    first_answer(frames, &resolved, call.include_in_body).await
}

#[derive(Default)]
pub(super) struct RelayModel {
    pub(super) requested: String,
    data: JsonObject,
    fallback: FallbackMeta,
    mismatch_logged: bool,
}

impl RelayModel {
    pub(super) fn new(request: &ChatRequest, group: &str, hidden: &JsonObject) -> Self {
        let model = request.model.as_deref().unwrap_or(group);
        let data = transcode(&request.passthrough)
            .inspect_err(|error| tracing::warn!(%error, "cannot read stream model options"))
            .unwrap_or_default();
        Self {
            requested: model.to_owned(),
            data,
            fallback: fallback_metadata(hidden),
            mismatch_logged: false,
        }
    }

    pub(super) fn frame(&mut self, body: JsonObject, wrapper: Option<String>) -> io::Result<Bytes> {
        let mut item = stream_chunk(body, JsonObject::new(), wrapper);
        let input = RestampInput {
            requested_model: &self.requested,
            request_data: &self.data,
            fallback_attempted: self.fallback.attempted,
            fallback_model: self.fallback.model.as_deref(),
            is_model_router: |model| is_model_router_call(Some(model), None),
        };
        self.mismatch_logged = restamp_chunk_model(&mut item, &input, self.mismatch_logged);
        let StreamItem::Chunk(chunk) = item else {
            return Err(io::Error::other("expected a chat stream chunk"));
        };
        let text = serde_json::to_string(&chunk.body)?;
        Ok(Bytes::from(sse_data_frame(&text)))
    }
}

fn route_headers(
    answer: &ChatStreamAnswer,
    deployment: &ChatDeployment,
    call: &CallContext<'_>,
) -> HeaderMap {
    let mut resolved = stream_headers(
        &answer.upstream_headers,
        deployment,
        call.id,
        answer.upstream_time,
        call.started.elapsed(),
    );
    // first_chunk_answer's streaming branch adds the buffering headers back; a JSON error keeps the deployment set.
    resolved.remove("cache-control");
    resolved.remove("x-accel-buffering");
    resolved
}

// a stepped request builds its caller after the headers hook; a bare one adds its guardrail headers to the route's
async fn resolved_caller(
    stepped: Option<Stepped>,
    stream: Option<StreamCaller>,
    headers: &mut HeaderMap,
) -> Result<Option<StreamCaller>, ChatStreamError> {
    if let Some(step) = stepped {
        return Box::pin(stepped_caller(step, headers)).await.map(Some);
    }
    if let Some(bare) = &stream {
        guardrail_headers(headers, &bare.data);
    }
    Ok(stream)
}

// a stepped request's caller: the headers hook answers before the body starts, and the stream hands on the hooked data
async fn stepped_caller(
    step: Stepped,
    headers: &mut HeaderMap,
) -> Result<StreamCaller, ChatStreamError> {
    let Stepped {
        hooked:
            Hooked {
                hooks,
                mut data,
                logging,
                ..
            },
        server,
        parts,
        client_model,
        cache,
        failure,
        ..
    } = step;
    hooks.stream_headers(&data, headers).await;
    // _process_llm_request hands the stream generators the model the client asked for
    if let Some(model) = client_model {
        data.insert(CLIENT_MODEL_KEY.to_owned(), JsonValue::String(model));
    }
    let converted = serde_json::from_value(JsonValue::Object(data))
        .map_err(|source| ChatStreamError::RequestData { source })?;
    Ok(StreamCaller {
        server,
        source_key: Some(hooks.key),
        data: converted,
        parts,
        logging: Some(logging),
        cache,
        failure: Some(failure),
    })
}

// A final unterminated SSE event can still carry the provider's last usage report.
pub(super) async fn next_batch(
    upstream: &mut BoxStream<'static, Result<Vec<u8>, HttpError>>,
    parser: &mut SseParser,
    origin: &Origin,
    usage: &Accumulator,
) -> io::Result<Vec<Vec<u8>>> {
    let read = upstream.next().await.transpose().map_err(timed_out);
    if let (Err(error), Origin::Provider(provider)) = (&read, origin)
        && usage.is_terminal_reset(&provider.slug, error)
    {
        return Ok(vec![b"[DONE]".to_vec()]);
    }
    if let Some(bytes) = read.map_err(io::Error::other)? {
        return parser.push(&bytes).map_err(io::Error::other);
    }
    let mut last = parser.finish();
    last.push(b"[DONE]".to_vec());
    Ok(last)
}

pub(super) async fn close(
    usage: &mut Accumulator,
    counter: &Arc<Counter>,
    tracker: &TaskTracker,
) -> io::Result<(Vec<JsonObject>, Option<String>)> {
    let tokens = Arc::clone(counter);
    let mut collected = mem::take(usage);
    let wrapper = collected.frame_model(true).map(str::to_owned);
    let frames = tracker
        .spawn_blocking(move || Handle::current().block_on(collected.finish(tokens.as_ref())))
        .await
        .map_err(io::Error::other)?
        .map_err(io::Error::other)?;
    Ok((frames, wrapper))
}

pub(super) fn stream_chunk(
    mut body: JsonObject,
    hidden: JsonObject,
    wrapper: Option<String>,
) -> StreamItem {
    if let Some(name) = wrapper {
        body.insert("model".to_owned(), Json::Text(name));
    }
    body.shift_remove("_hidden_params");
    StreamItem::Chunk(StreamChunk {
        body,
        kind: ChunkKind::ModelStream,
        hidden,
    })
}
