use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::GoogleGeneration;
use super::pipeline::{Held, VERSION};
use crate::api::genai_routes::ports::{GenerateContentCall, GenerationAnswer, GenerationBody};
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::response_tail::google::GoogleStream;
use crate::app::inference::json_tail::{TailCall, finish_json};
use crate::shared_stream::call::SharedSource;

pub(super) async fn stream_answer(
    generation: &GoogleGeneration,
    call: &GenerateContentCall<'_, UserAPIKeyAuth>,
    held: &Held,
    source: SharedSource,
    hidden: JsonMap,
) -> Result<GenerationAnswer, LlmApiFailure> {
    let state = &generation.state;
    let tail = TailCall {
        state,
        key: call.key,
        request: call.request,
        call_id: held.call_id.as_deref(),
        version: VERSION,
    };
    let logging = held
        .logging
        .as_ref()
        .and_then(|lent| lent.lock().unwrap_or_else(PoisonError::into_inner).take())
        .map(|written| Arc::new(Mutex::new(written)));
    let preparation = GoogleStream {
        state,
        logging,
        client_model: None,
    };
    let (headers, stream) = preparation
        .prepare(&tail, &held.data, source, hidden)
        .await?;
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
