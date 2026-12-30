use betterlite_http::{error::HttpError, proxy::timed_out};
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

use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::chat::ChatStreamAnswer;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::deployment::Provider;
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

pub(crate) async fn render_stream(
    answer: ChatStreamAnswer,
    deployment: &ChatDeployment,
    call: &CallContext<'_>,
    state: &ChatRouteState,
    prepared: PreparedChat,
) -> Response {
    let mut request = prepared.request;
    request
        .model
        .get_or_insert_with(|| deployment.model_group.clone());
    let (stepped, stream) = (prepared.stepped, prepared.stream);
    let mut resolved = route_headers(&answer, deployment, call);
    let built = match Box::pin(resolved_caller(stepped, stream, &mut resolved)).await {
        Ok(built) => built,
        Err(error) => return internal_failure(&error.to_string(), call, Some(deployment)),
    };
    // the bare route has no server to build the generator from, so it keeps the plain relay
    let frames = match built {
        Some(caller) => {
            let input = ChatStreamInput {
                upstream: answer.body,
                upstream_headers: &answer.upstream_headers,
                caller,
                deployment,
                request: &request,
                executor: Arc::clone(&state.executor),
                call_id: call.id,
                now: SystemTime::now,
                counter: Arc::clone(&state.counter),
            };
            match Box::pin(chat_stream(input)).await {
                Ok(frames) => frames,
                Err(error) => return internal_failure(&error.to_string(), call, Some(deployment)),
            }
        }
        None => relay_bytes(
            answer,
            &request,
            deployment,
            Arc::clone(&state.executor),
            Arc::clone(&state.counter),
        )
        .boxed(),
    };
    first_answer(frames, &resolved, call.include_in_body).await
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
) -> io::Result<Vec<JsonObject>> {
    let mut collected = mem::take(usage);
    let tokens = Arc::clone(counter);
    tracker
        .spawn_blocking(move || Handle::current().block_on(collected.finish(tokens.as_ref())))
        .await
        .map_err(io::Error::other)?
        .map_err(io::Error::other)
}

pub(super) fn assembly_model(deployment: &ChatDeployment) -> &str {
    match &deployment.provider {
        Provider::OpenAi { model } => model,
        Provider::Unsupported { model } => match model.split_once('/') {
            Some(("azure" | "azure_ai", _)) => "",
            Some((_, name)) => name,
            None => model,
        },
    }
}
