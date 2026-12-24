use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use axum::http::HeaderMap;
use betterlite_auth::auth_request_policy::bytes::check_response_size;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::GoogleGeneration;
use super::pipeline::{GenerationError, Held, VERSION};
use crate::api::genai_routes::ports::{GenerateContentCall, GenerationAnswer, GenerationBody};
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::response_tail::{finish_body, header_cost, header_input};
use crate::app::inference::chat_stream::ProxySlotRelease;
use crate::app::inference::chat_stream::logging::{ChatRequestLogging, LoggedRequest};
use crate::app::inference::stream_generator::stream_generator;
use crate::auth::auth_headers::lowercased_headers;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::KeyHeaderView;
use crate::data_generator_select::{AsyncDataGenerator as _, GeneratorInput};
use crate::proxy_logging::state::route_hooks::post_call_success_hook;
// ast-grep-ignore: no-long-names - ProxyLogging owns this hook name
use crate::proxy_logging::state::route_hooks::post_call_response_headers_hook as header_hook;
use crate::routes::chat::call_hooks::overlay;
use crate::shared_stream::call::SharedSource;
use crate::sse_data_generator::types::StreamSource;
use crate::state::logging_wiring::Slot;
use crate::stream_cleanup::cleanup::DisconnectCleanup;
use crate::stream_cleanup::ports::RequestLogging;

const HIDDEN_PARAMS: &str = "_hidden_params";

// the streaming branch: the headers hook, the custom headers under its headers, and the select_data_generator stream
pub(super) async fn stream_answer(
    generation: &GoogleGeneration,
    call: &GenerateContentCall<'_, UserAPIKeyAuth>,
    held: &Held,
    source: SharedSource,
    hidden: JsonMap,
) -> Result<GenerationAnswer, LlmApiFailure> {
    let request_headers = lowercased_headers(&call.request.headers);
    let state = &generation.state;
    // the provider stream is no JSON document, so the hook reads the response as None
    let callback = header_hook(
        &state.shared.proxy_logging,
        &held.data,
        call.key,
        &JsonValue::Null,
        Some(&request_headers),
    )
    .await;
    let cost = hidden.get("response_cost").cloned();
    let mut headers = success_headers(generation, call.key, held, &hidden, cost)?;
    overlay(&mut headers, callback);
    let disconnect = cleanup(generation, held)?;
    let generator = stream_generator(state, Arc::new(disconnect), None).await;
    let carried = serde_json::from_value::<JsonObject>(JsonValue::Object(hidden))
        .map_err(GenerationError::from)?;
    let stream = generator.generate(GeneratorInput {
        response: StreamSource {
            items: source.items,
            hidden: carried,
            snapshot: source.snapshot,
        },
        key: call.key.clone(),
        request_data: held.data.clone().into_iter().collect(),
        request: Some(call.request.clone()),
        responses_stream_errors: false,
    });
    Ok(GenerationAnswer {
        headers,
        body: GenerationBody::Events(stream),
    })
}

// the JSON tail: the success hook over the response with its hidden params, then the custom headers from the hidden params it hands back
pub(super) async fn json_answer(
    generation: &GoogleGeneration,
    call: &GenerateContentCall<'_, UserAPIKeyAuth>,
    held: &mut Held,
    mut body: JsonMap,
    hidden: JsonMap,
) -> Result<GenerationAnswer, LlmApiFailure> {
    body.insert(HIDDEN_PARAMS.to_owned(), JsonValue::Object(hidden.clone()));
    let mut answered = post_call_success_hook(
        &generation.state.shared.proxy_logging,
        &mut held.data,
        call.key,
        JsonValue::Object(body),
    )
    .await?;
    // getattr(response, "_hidden_params", {}) read again after the hook, over what the call returned
    let mut current = hidden;
    if let Some(JsonValue::Object(updated)) = answered.get(HIDDEN_PARAMS) {
        current.extend(updated.clone());
    }
    let cost = header_cost(&current, &held.data);
    let headers = success_headers(generation, call.key, held, &current, cost)?;
    if let JsonValue::Object(fields) = &mut answered {
        finish_body(fields, &held.data);
    }
    sized(generation, call, held, &answered, headers).await
}

// the headers hook over the finished body, then check_response_size_is_safe
async fn sized(
    generation: &GoogleGeneration,
    call: &GenerateContentCall<'_, UserAPIKeyAuth>,
    held: &Held,
    answered: &JsonValue,
    mut headers: HeaderMap,
) -> Result<GenerationAnswer, LlmApiFailure> {
    let state = &generation.state;
    let request_headers = lowercased_headers(&call.request.headers);
    let callback = header_hook(
        &state.shared.proxy_logging,
        &held.data,
        call.key,
        answered,
        Some(&request_headers),
    )
    .await;
    overlay(&mut headers, callback);
    let encoded = serde_json::to_vec(answered).map_err(GenerationError::from)?;
    let policy = &state.config.sections.auth_request_policy;
    check_response_size(&encoded, policy.max_response_size_mb)
        .map_err(|error| LlmApiFailure::Proxy(Box::new(error.into_proxy_exception())))?;
    let document = serde_json::from_slice(&encoded).map_err(GenerationError::from)?;
    Ok(GenerationAnswer {
        headers,
        body: GenerationBody::Json(document),
    })
}

fn success_headers(
    generation: &GoogleGeneration,
    key: &UserAPIKeyAuth,
    held: &Held,
    hidden: &JsonMap,
    cost: Option<JsonValue>,
) -> Result<HeaderMap, LlmApiFailure> {
    let view = KeyHeaderView::from_key(key).map_err(GenerationError::from)?;
    let mut input = header_input(view, held.call_id.as_deref(), hidden, &held.data, cost);
    input.version = Some(VERSION.to_owned());
    Ok(custom_headers(
        &input,
        generation.state.config.sections.detailed_timing,
    ))
}

// B8605's cleanup as chat_stream builds it, over the logging state the call wrote
fn cleanup(
    generation: &GoogleGeneration,
    held: &Held,
) -> Result<DisconnectCleanup<UserAPIKeyAuth>, LlmApiFailure> {
    let state = &generation.state;
    let tracker = state.shared.http.tracker.clone();
    let written = held
        .logging
        .as_ref()
        .and_then(|lent| lent.lock().unwrap_or_else(PoisonError::into_inner).take());
    let logged = match written {
        Some(logging) => {
            let wiring =
                Slot::wiring(state).map_err(|error| GenerationError::Wiring(Box::new(error)))?;
            Some(LoggedRequest {
                state: Arc::new(Mutex::new(logging)),
                parking: None,
                success: Arc::clone(&wiring.success),
            })
        }
        None => None,
    };
    let logging: Arc<dyn RequestLogging> = Arc::new(ChatRequestLogging {
        logged,
        tracker: tracker.clone(),
        now: SystemTime::now,
    });
    Ok(DisconnectCleanup {
        logging,
        slots: Arc::new(ProxySlotRelease {
            logging: Arc::clone(&state.shared.proxy_logging),
            call_id: held.call_id.clone().unwrap_or_default(),
        }),
        tracker,
        disable_streaming_logging: state.config.sections.streaming_logging.disable,
    })
}
