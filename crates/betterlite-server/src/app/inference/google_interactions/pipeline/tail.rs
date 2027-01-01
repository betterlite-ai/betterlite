use std::sync::Arc;
use std::time::SystemTime;

use axum::Json as AxumJson;
use axum::body::Body;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::api::anthropic_messages_routes::restamp::override_model;
use crate::api::llm_api_exception::LlmApiFailure;
use crate::app::inference::chat_stream::ProxySlotRelease;
use crate::app::inference::chat_stream::logging::ChatRequestLogging;
use crate::app::inference::json_tail::{
    PipelineError, TailCall, finish_json, hooked_headers, success_headers,
};
use crate::app::inference::stream_generator::stream_generator;
use crate::data_generator_select::{AsyncDataGenerator as _, GeneratorInput};
use crate::shared_stream::call::SharedSource;
use crate::sse_data_generator::types::StreamSource;
use crate::state::ServerState;
use crate::stream_cleanup::cleanup::DisconnectCleanup;
use crate::stream_cleanup::ports::RequestLogging;

// what the tails read off the request besides the data
pub(super) struct Caller<'call> {
    pub(super) key: &'call UserAPIKeyAuth,
    pub(super) request: &'call Parts,
    // the model the client named before an alias rewrote it
    pub(super) client_model: Option<&'call str>,
    pub(super) version: &'call str,
}

// the JSON tail of _process_llm_request: the client's model back on the body, the success hook, the custom headers and the size check
pub(super) async fn json_tail(
    state: &ServerState,
    call: &Caller<'_>,
    data: &mut JsonMap,
    call_id: &str,
    body: JsonMap,
    hidden: JsonMap,
) -> Result<Response, LlmApiFailure> {
    let tail = TailCall {
        state,
        key: call.key,
        request: call.request,
        call_id: Some(call_id),
        version: call.version,
    };
    let mut answer = finish_json::<JsonMap, _>(&tail, data, body, hidden.clone()).await?;
    // the success hook runs first, so a hook that rewrites the model cannot leave the provider's name on the answer
    override_model(&mut answer.body, &hidden, data, call.client_model);
    let mut response = (StatusCode::OK, AxumJson(answer.body)).into_response();
    response.headers_mut().extend(answer.headers);
    Ok(response)
}

// the streaming branch: the headers hook with no body, the custom headers under its headers, and the select_data_generator stream
pub(super) async fn stream_tail(
    state: &Arc<ServerState>,
    call: &Caller<'_>,
    data: &JsonMap,
    call_id: &str,
    source: SharedSource,
    hidden: JsonMap,
) -> Result<Response, LlmApiFailure> {
    let tail = TailCall {
        state,
        key: call.key,
        request: call.request,
        call_id: Some(call_id),
        version: call.version,
    };
    let cost = hidden.get("response_cost").cloned();
    let custom = success_headers(&tail, data, &hidden, cost)?;
    // the provider stream is no JSON document, so the hook reads the response as None
    let headers = hooked_headers(&tail, data, &JsonValue::Null, custom).await;
    // the create's own callbacks log the stream, so the disconnect cleanup holds no logging state
    let tracker = state.shared.http.tracker.clone();
    let logging: Arc<dyn RequestLogging> = Arc::new(ChatRequestLogging {
        logged: None,
        tracker: tracker.clone(),
        now: SystemTime::now,
    });
    let cleanup = DisconnectCleanup {
        logging,
        slots: Arc::new(ProxySlotRelease {
            logging: Arc::clone(&state.shared.proxy_logging),
            call_id: call_id.to_owned(),
        }),
        tracker,
        disable_streaming_logging: state.config.sections.streaming_logging.disable,
    };
    let generator = stream_generator(state, Arc::new(cleanup), None).await;
    let carried = serde_json::from_value::<JsonObject>(JsonValue::Object(hidden))
        .map_err(PipelineError::from)?;
    let events = generator.generate(GeneratorInput {
        response: StreamSource {
            items: source.items,
            hidden: carried,
            snapshot: source.snapshot,
        },
        key: call.key.clone(),
        request_data: data.clone().into_iter().collect(),
        request: Some(call.request.clone()),
        responses_stream_errors: false,
    });
    let mut response = Response::new(Body::from_stream(events));
    let all = response.headers_mut();
    all.extend(headers);
    all.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    all.insert("x-accel-buffering", HeaderValue::from_static("no"));
    if !all.contains_key(CONTENT_TYPE) {
        all.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream; charset=utf-8"),
        );
    }
    Ok(response)
}
