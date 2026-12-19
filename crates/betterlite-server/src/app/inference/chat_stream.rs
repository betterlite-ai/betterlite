mod assembly;
pub(crate) mod end_of_stream;
pub(crate) mod logging;
pub(crate) mod snapshot;
mod tests;

use std::io;
use std::sync::{Arc, Mutex};

use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request};
use betterlite_auth::resolved_key::auth::{AuthError, UserAPIKeyAuth};
use betterlite_config::sections::fallback_errors::FallbackErrors;
use betterlite_core::api::request_intake::input::RequestIntakeResult;
use betterlite_guardrails::guardrail_metadata::{
    RequestData as GuardrailData, logging_caching_headers,
};
use betterlite_http::error::HttpError;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use bytes::Bytes;
use futures_util::stream::BoxStream;
use tokio_util::task::TaskTracker;

use self::end_of_stream::StreamEnd;
use self::logging::ChatRequestLogging;
use self::snapshot::ChunkLog;
use super::stream_generator::stream_generator;
use crate::api::proxy_endpoint_support::release_parallel_slot;
use crate::api::request_intake::IntakeCaller;
use crate::data_generator_select::{AsyncDataGenerator as _, GeneratorInput};
use crate::management_effects::wrapper::default_management_auth;
use crate::proxy_logging::state::ProxyLogging;
use crate::routes::chat::streaming::items::{UpstreamItems, upstream_items};
use crate::sse_data_generator::types::{CollectedStream, StreamSnapshot, StreamSource};
use crate::state::ServerState;
use crate::stream_cleanup::cleanup::DisconnectCleanup;
use crate::stream_cleanup::fallback_flag::drop_fallback_errors_flag;
use crate::stream_cleanup::ports::{CleanupError, CleanupFuture, RequestLogging, SlotRelease};

const FALLBACK_ERRORS_FLAG: &str = "include_fallback_errors";
const CLIENT_MODEL_KEY: &str = "_litellm_client_requested_model";
const RATE_LIMIT_HEADERS: [&str; 4] = [
    "x-ratelimit-limit-requests",
    "x-ratelimit-remaining-requests",
    "x-ratelimit-limit-tokens",
    "x-ratelimit-remaining-tokens",
];

#[derive(Debug, thiserror::Error)]
pub(crate) enum ChatStreamError {
    #[error("the caller's key could not be read: {source}")]
    Key {
        #[source]
        source: AuthError,
    },
    #[error("the request data could not be handed to the stream: {source}")]
    RequestData {
        #[source]
        source: serde_json::Error,
    },
}

// What the generator reads from the route: the server, the caller's key, the request data and the request
pub(crate) struct StreamCaller {
    pub(crate) server: Arc<ServerState>,
    pub(crate) source_key: Option<UserAPIKeyAuth>,
    pub(crate) data: JsonObject,
    pub(crate) parts: Parts,
}

pub(crate) struct ChatStreamInput<'input> {
    pub(crate) upstream: BoxStream<'static, Result<Vec<u8>, HttpError>>,
    pub(crate) upstream_headers: &'input HeaderMap,
    pub(crate) caller: StreamCaller,
    pub(crate) deployment: &'input ChatDeployment,
    pub(crate) request: &'input ChatRequest,
    pub(crate) executor: Arc<ChatExecutor>,
    pub(crate) call_id: &'input str,
}

// _arelease_max_parallel_requests_on_disconnect over the v3 limiter, which finds this request's stash by its call id
pub(crate) struct ProxySlotRelease {
    pub(crate) logging: Arc<ProxyLogging>,
    pub(crate) call_id: String,
}

impl SlotRelease<UserAPIKeyAuth> for ProxySlotRelease {
    fn release_on_disconnect<'call>(
        &'call self,
        key: &'call UserAPIKeyAuth,
    ) -> CleanupFuture<'call, Result<(), CleanupError>> {
        Box::pin(async move {
            let limiter = self.logging.parallel_limiter();
            release_parallel_slot(&limiter, key, Some(&self.call_id))
                .await
                .map_err(|failure| CleanupError::Port(failure.to_string()))
        })
    }
}

// add_litellm_data_to_request's data, then the include_fallback_errors pop LiteLLM runs on every chat request
pub(crate) fn stream_caller(
    caller: &IntakeCaller,
    intake: Option<&RequestIntakeResult>,
    body: &[u8],
    client_model: Option<String>,
    request: &mut ChatRequest,
) -> Option<StreamCaller> {
    // _read_request_body reads an empty body as {}, and the route already refused any other unreadable body
    let mut data = match intake {
        Some(result) => result.data.clone(),
        None => serde_json::from_slice::<JsonObject>(body).unwrap_or_default(),
    };
    let unset = FallbackErrors::default();
    let section = caller
        .server
        .as_ref()
        .map_or(&unset, |server| &server.config.sections.fallback_errors);
    drop_fallback_errors_flag(section, &mut data);
    // Router._acompletion pops the flag before the provider call, so it never reaches the upstream body
    request.passthrough.shift_remove(FALLBACK_ERRORS_FLAG);
    if let Some(model) = client_model {
        data.insert(CLIENT_MODEL_KEY.to_owned(), Json::Text(model));
    }
    let server = caller.server.as_ref().map(Arc::clone)?;
    let (mut parts, ()) = Request::new(()).into_parts();
    parts.method = Method::POST;
    parts.uri = caller.uri.clone();
    parts.headers = caller.headers.clone();
    let source_key = caller
        .auth
        .as_ref()
        .and_then(|auth| auth.principal.source_key.0.clone());
    Some(StreamCaller {
        server,
        source_key,
        data,
        parts,
    })
}

// select_data_generator's stream for a chat answer, with B8605's cleanup on the server's tracker
pub(crate) async fn chat_stream(
    input: ChatStreamInput<'_>,
) -> Result<BoxStream<'static, Result<Bytes, io::Error>>, ChatStreamError> {
    let server = Arc::clone(&input.caller.server);
    let key = default_management_auth(input.caller.source_key.as_ref())
        .map_err(|source| ChatStreamError::Key { source })?;
    let request_data = serde_json::to_vec(&input.caller.data)
        .and_then(|encoded| serde_json::from_slice(&encoded))
        .map_err(|source| ChatStreamError::RequestData { source })?;
    let tracker = server.shared.http.tracker.clone();
    let logging = Arc::new(ChatRequestLogging {
        logged: None,
        tracker: tracker.clone(),
    });
    let request_logging: Arc<dyn RequestLogging> = Arc::<ChatRequestLogging>::clone(&logging);
    let cleanup = DisconnectCleanup {
        logging: request_logging,
        slots: Arc::new(ProxySlotRelease {
            logging: Arc::clone(&server.shared.proxy_logging),
            call_id: input.call_id.to_owned(),
        }),
        tracker: tracker.clone(),
        disable_streaming_logging: server.config.sections.streaming_logging.disable,
    };
    let (source, parts) = stream_source(input, logging, tracker);
    let generator = stream_generator(&server, Arc::new(cleanup), None).await;
    Ok(generator.generate(GeneratorInput {
        response: source,
        key,
        request_data,
        request: Some(parts),
        responses_stream_errors: false,
    }))
}

// CustomStreamWrapper over the provider's SSE, with the ChunkLog the cleanup reads after the body is gone
fn stream_source(
    input: ChatStreamInput<'_>,
    logging: Arc<ChatRequestLogging>,
    tracker: TaskTracker,
) -> (StreamSource, Parts) {
    let log = chunk_log(&input.caller.data, input.deployment);
    let hidden = hidden_params(input.deployment, input.upstream_headers);
    let snapshot: Arc<dyn StreamSnapshot> = Arc::new(log.clone());
    let request = input.request;
    let source = UpstreamItems {
        upstream: input.upstream,
        model: request.model.clone().unwrap_or_default(),
        include_usage: request
            .stream_options
            .as_ref()
            .is_some_and(|chosen| chosen.include_usage == Some(true)),
        executor: input.executor,
        hidden: hidden.clone(),
        end: StreamEnd {
            logging,
            log,
            request_data: input.caller.data,
            tracker,
        },
    };
    let generated = StreamSource {
        items: upstream_items(source, input.deployment),
        hidden,
        snapshot: Some(snapshot),
    };
    (generated, input.caller.parts)
}

// get_custom_headers' get_logging_caching_headers(request_data): the guardrail and policy headers the request data carries
pub(crate) fn guardrail_headers(headers: &mut HeaderMap, caller: Option<&StreamCaller>) {
    let Some(stream) = caller else {
        return;
    };
    let fields = serde_json::to_vec(&stream.data)
        .and_then(|encoded| serde_json::from_slice::<GuardrailData>(&encoded));
    let entries = match fields.map(|read| logging_caching_headers(&read)) {
        Ok(Ok(entries)) => entries,
        Ok(Err(error)) => {
            tracing::warn!(%error, "the guardrail headers cannot be built");
            return;
        }
        Err(error) => {
            tracing::warn!(%error, "the request data cannot be read as guardrail metadata");
            return;
        }
    };
    for (name, value) in entries {
        if let (Ok(header), Ok(text)) = (HeaderName::try_from(name), HeaderValue::try_from(value)) {
            headers.insert(header, text);
        }
    }
}

// CustomStreamWrapper keeps the messages when they are a list, and the model without its provider prefix
fn chunk_log(data: &JsonObject, deployment: &ChatDeployment) -> ChunkLog {
    let messages = match data.get("messages") {
        Some(Json::List(messages)) => Some(messages.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_))
        | None => None,
    };
    let litellm_model = deployment.litellm_model.as_str();
    let model = litellm_model
        .split_once('/')
        .map_or(litellm_model, |(_, name)| name);
    ChunkLog {
        stream: Arc::new(Mutex::new(CollectedStream {
            chunks: Vec::new(),
            messages,
            model: Some(model.to_owned()),
        })),
    }
}

// _hidden_params: the deployment id the keepalive lookup reads and the provider headers as llm_provider-{name}
fn hidden_params(deployment: &ChatDeployment, upstream_headers: &HeaderMap) -> JsonObject {
    let mut headers = JsonObject::new();
    for (name, value) in upstream_headers {
        let Ok(text) = value.to_str() else {
            continue;
        };
        let forwarded = if name.as_str().contains("llm_provider") {
            name.as_str().to_owned()
        } else {
            format!("llm_provider-{name}")
        };
        headers.insert(forwarded, Json::Text(text.to_owned()));
    }
    // get_response_headers also keeps OpenAI's four rate limit headers under their own names
    for name in RATE_LIMIT_HEADERS {
        if let Some(Ok(text)) = upstream_headers.get(name).map(HeaderValue::to_str) {
            headers.insert(name.to_owned(), Json::Text(text.to_owned()));
        }
    }
    JsonObject::from([
        (
            "model_id".to_owned(),
            Json::Text(deployment.model_id.clone()),
        ),
        ("additional_headers".to_owned(), Json::Object(headers)),
    ])
}
