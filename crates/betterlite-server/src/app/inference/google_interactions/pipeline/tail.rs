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

use crate::api::llm_api_exception::LlmApiFailure;
use crate::app::inference::chat_stream::logging::{ChatRequestLogging, disconnect_cleanup};
use crate::app::inference::json_tail::{
    PipelineError, TailCall, TailSource, finish_json, hooked_headers, success_headers,
};
use crate::app::inference::stream_generator::stream_generator;
use crate::custom_headers::input::LoggingHeaderView;
use crate::data_generator_select::{AsyncDataGenerator as _, GeneratorInput};
use crate::shared_stream::call::SharedSource;
use crate::sse_data_generator::types::StreamSource;
use crate::state::ServerState;
use crate::stream_cleanup::ports::RequestLogging;

// what the tails read off the request besides the data
pub(super) struct Caller<'call> {
    pub(super) key: &'call UserAPIKeyAuth,
    pub(super) request: &'call Parts,
    // the model the client named before an alias rewrote it
    pub(super) client_model: Option<&'call str>,
    pub(super) version: &'call str,
}

// the tail call with the client's model, which finish_json restores after the success hook and before the headers hook
struct Restamped<'call> {
    call: TailCall<'call>,
    client_model: Option<&'call str>,
}

impl TailSource for Restamped<'_> {
    fn tail(&self) -> &TailCall<'_> {
        &self.call
    }

    fn logging(&self) -> Option<&LoggingHeaderView> {
        None
    }

    fn unbilled(&self) -> bool {
        false
    }

    fn client_model(&self) -> Option<&str> {
        self.client_model
    }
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
    let tail = Restamped {
        call: TailCall {
            state,
            key: call.key,
            request: call.request,
            call_id: Some(call_id),
            version: call.version,
        },
        client_model: call.client_model,
    };
    let answer = finish_json::<JsonMap, _>(&tail, data, body, hidden).await?;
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
    let logging: Arc<dyn RequestLogging> = Arc::new(ChatRequestLogging {
        logged: None,
        tracker: state.shared.http.tracker.clone(),
        now: SystemTime::now,
    });
    let cleanup = disconnect_cleanup(state, logging, call_id);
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
