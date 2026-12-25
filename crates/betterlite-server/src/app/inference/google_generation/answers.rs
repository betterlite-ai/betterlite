use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::GoogleGeneration;
use super::pipeline::{Held, VERSION};
use crate::api::genai_routes::ports::{GenerateContentCall, GenerationAnswer, GenerationBody};
use crate::api::llm_api_exception::LlmApiFailure;
use crate::app::inference::chat_stream::ProxySlotRelease;
use crate::app::inference::chat_stream::logging::{ChatRequestLogging, LoggedRequest};
use crate::app::inference::json_tail::{
    PipelineError, TailCall, finish_json, hooked_headers, success_headers,
};
use crate::app::inference::stream_generator::stream_generator;
use crate::data_generator_select::{AsyncDataGenerator as _, GeneratorInput};
use crate::shared_stream::call::SharedSource;
use crate::sse_data_generator::types::StreamSource;
use crate::state::logging_wiring::Slot;
use crate::stream_cleanup::cleanup::DisconnectCleanup;
use crate::stream_cleanup::ports::RequestLogging;

// the streaming branch: the headers hook, the custom headers under its headers, and the select_data_generator stream
pub(super) async fn stream_answer(
    generation: &GoogleGeneration,
    call: &GenerateContentCall<'_, UserAPIKeyAuth>,
    held: &Held,
    source: SharedSource,
    hidden: JsonMap,
) -> Result<GenerationAnswer, LlmApiFailure> {
    let state = &generation.state;
    let cost = hidden.get("response_cost").cloned();
    let tail = TailCall {
        state,
        key: call.key,
        request: call.request,
        call_id: held.call_id.as_deref(),
        version: VERSION,
    };
    let custom = success_headers(&tail, &held.data, &hidden, cost)?;
    // the provider stream is no JSON document, so the hook reads the response as None
    let headers = hooked_headers(&tail, &held.data, &JsonValue::Null, custom).await;
    let disconnect = cleanup(generation, held)?;
    let generator = stream_generator(state, Arc::new(disconnect), None).await;
    let carried = serde_json::from_value::<JsonObject>(JsonValue::Object(hidden))
        .map_err(PipelineError::from)?;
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

// the JSON tail, shared with every base_process_llm_request pipeline
pub(super) async fn json_answer(
    generation: &GoogleGeneration,
    call: &GenerateContentCall<'_, UserAPIKeyAuth>,
    held: &mut Held,
    body: JsonMap,
    hidden: JsonMap,
) -> Result<GenerationAnswer, LlmApiFailure> {
    let tail = TailCall {
        state: &generation.state,
        key: call.key,
        request: call.request,
        call_id: held.call_id.as_deref(),
        version: VERSION,
    };
    let answered = finish_json(&tail, &mut held.data, body, hidden).await?;
    Ok(GenerationAnswer {
        headers: answered.headers,
        body: GenerationBody::Json(answered.body),
    })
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
                Slot::wiring(state).map_err(|error| PipelineError::Wiring(Box::new(error)))?;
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
