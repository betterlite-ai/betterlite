use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_translation::{
    BaseTranslation, GuardrailToApply, TranslationCall,
};
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::{PostCallServices, gate, guardrail_listed_in, model_merged_data};
use crate::guardrails::callback_caps::caps::CallbackCapabilities;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{GuardrailEvent, ProxyCallback};
use crate::guardrails::pipeline_slots::streaming::stream_gated_guardrail_names;
use betterlite_server_base::stream_chunks::serialize::chunk_response_text;
use betterlite_server_base::stream_chunks::{ChunkKind, StreamChunk, StreamItem};

const A2A_KEYS: [&str; 3] = ["jsonrpc", "id", "result"];
const HIDDEN_PARAMS: &str = "_hidden_params";

// B8399 implements this over betterlite-a2a's extract_text_from_a2a_response
pub trait A2aText: Send + Sync {
    fn extract_text(&self, response: &JsonObject) -> Result<String, ProxyHookError>;
}

// The endpoint translation the caller's route resolves to; the stream gate reads only these two facts
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamTranslation {
    Absent,
    Present { assembles: bool },
}

pub trait StreamTranslationSource: Send + Sync {
    fn translation(&self, user_api_key_dict: &UserAPIKeyAuth) -> StreamTranslation;
}

// LiteLLM's async_post_call_streaming_hook arguments, with the chunk as the generator sees it
pub struct StreamingChunkCall<'call> {
    pub data: &'call JsonMap,
    pub response: StreamItem,
    pub user_api_key_dict: &'call UserAPIKeyAuth,
    pub str_so_far: Option<&'call str>,
}

// LiteLLM's per-chunk hook carries only the translation's streamable guardrails and its assembling flag
struct StreamMarker<const ASSEMBLES: bool>;

#[derive(Debug, thiserror::Error)]
#[error("the stream marker translation never fails")]
struct StreamMarkerFailure;

impl<const ASSEMBLES: bool> BaseTranslation for StreamMarker<ASSEMBLES> {
    type LogTarget = ();
    type Failure = StreamMarkerFailure;

    const ASSEMBLES_STREAMED_RESPONSE: bool = ASSEMBLES;

    fn process_input_messages<G>(
        &self,
        _data: &mut BTreeMap<String, GuardrailValue>,
        _guardrail: &GuardrailToApply<G>,
        _logging_obj: Option<&mut ()>,
    ) -> impl Future<Output = Result<(), Self::Failure>> + Send
    where
        G: GuardrailContract + Send + Sync,
    {
        ready(Ok(()))
    }

    fn process_output_response<G>(
        &self,
        response: GuardrailValue,
        _guardrail: &GuardrailToApply<G>,
        _call: TranslationCall<'_, ()>,
    ) -> impl Future<Output = Result<GuardrailValue, Self::Failure>> + Send
    where
        G: GuardrailContract + Send + Sync,
    {
        let unchanged = self.post_call_hook_response(response);
        ready(Ok(unchanged))
    }
}

// LiteLLM's ProxyLogging.async_post_call_streaming_hook
pub async fn post_call_streaming_chunk(
    services: &PostCallServices,
    call: StreamingChunkCall<'_>,
    capabilities: &CallbackCapabilities,
) -> Result<StreamItem, ProxyHookError> {
    if !capabilities.needs_per_chunk_hook {
        return Ok(call.response);
    }
    let Some((kind, text)) = readable_chunk(services, &call.response)? else {
        return Ok(call.response);
    };
    let gated = if capabilities.guardrails.has_guardrail {
        pipeline_gated_names(services, call.data, call.user_api_key_dict)
    } else {
        BTreeSet::new()
    };
    let complete = complete_response(call.str_so_far, &text);
    let mut response = call.response;
    let mut merged: Option<JsonMap> = None;
    for callback in &capabilities.resolved_callbacks {
        if !chunk_callback_allowed(services, callback.as_ref(), call.data, &gated, &mut merged)? {
            continue;
        }
        if let Some(replaced) = callback
            .streaming_chunk(call.user_api_key_dict, &complete)
            .await?
        {
            response = replaced_item(kind, replaced)?;
        }
    }
    Ok(response)
}

// The chunk kind and the text get_response_string reads off it, or None when the hook sees no text
fn readable_chunk(
    services: &PostCallServices,
    item: &StreamItem,
) -> Result<Option<(ChunkKind, String)>, ProxyHookError> {
    let StreamItem::Chunk(chunk) = item else {
        return Ok(None);
    };
    let Some(text) = chunk_text(services, chunk)? else {
        return Ok(None);
    };
    Ok(Some((chunk.kind, text)))
}

fn chunk_text(
    services: &PostCallServices,
    chunk: &StreamChunk,
) -> Result<Option<String>, ProxyHookError> {
    match chunk.kind {
        ChunkKind::ModelStream | ChunkKind::ModelFull => Ok(Some(chunk_response_text(chunk))),
        ChunkKind::Event | ChunkKind::Plain => {
            if !A2A_KEYS.iter().all(|key| chunk.body.contains_key(*key)) {
                return Ok(None);
            }
            services.a2a_text.extract_text(&chunk.body).map(Some)
        }
    }
}

// stream_gated_guardrail_names over the caller's route translation, which our streaming never sees whole
fn pipeline_gated_names(
    services: &PostCallServices,
    data: &JsonMap,
    user_api_key_dict: &UserAPIKeyAuth,
) -> BTreeSet<String> {
    let callbacks = services.pipeline_callbacks.as_ref();
    match services.stream_translation.translation(user_api_key_dict) {
        StreamTranslation::Absent => BTreeSet::new(),
        StreamTranslation::Present { assembles: true } => {
            stream_gated_guardrail_names(data, Some(&StreamMarker::<true>), callbacks)
        }
        StreamTranslation::Present { assembles: false } => {
            stream_gated_guardrail_names(data, Some(&StreamMarker::<false>), callbacks)
        }
    }
}

fn complete_response(str_so_far: Option<&str>, text: &str) -> String {
    let mut complete = String::from(str_so_far.unwrap_or_default());
    complete.push_str(text);
    complete
}

// A guardrail skipped by a streamable pipeline never runs; any other one needs its model-merged gate
fn chunk_callback_allowed(
    services: &PostCallServices,
    callback: &dyn ProxyCallback,
    data: &JsonMap,
    gated: &BTreeSet<String>,
    merged: &mut Option<JsonMap>,
) -> Result<bool, ProxyHookError> {
    let Some(guardrail) = callback.guardrail() else {
        return Ok(true);
    };
    if guardrail_listed_in(guardrail, gated) {
        return Ok(false);
    }
    let guardrail_data = match merged.take() {
        Some(cached) => cached,
        None => model_merged_data(services, data)?,
    };
    let allowed = gate(guardrail, GuardrailEvent::PostCall, &guardrail_data)?;
    *merged = Some(guardrail_data);
    Ok(allowed)
}

// LiteLLM's generator formats what a callback returned, so the chunk keeps its kind and hidden params
fn replaced_item(kind: ChunkKind, value: JsonValue) -> Result<StreamItem, ProxyHookError> {
    match value {
        JsonValue::Object(fields) => object_chunk(kind, fields).map(StreamItem::Chunk),
        JsonValue::String(text) => Ok(StreamItem::Text(text)),
        other @ (JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::Array(_)) => Ok(StreamItem::Text(other.to_string())),
    }
}

fn object_chunk(kind: ChunkKind, fields: JsonMap) -> Result<StreamChunk, ProxyHookError> {
    let mut value = JsonValue::Object(fields);
    let hidden = match value
        .as_object_mut()
        .and_then(|body| body.remove(HIDDEN_PARAMS))
    {
        Some(hidden) => serde_json::from_value::<JsonObject>(hidden)
            .map_err(|error| ProxyHookError::Other(error.to_string()))?,
        None => JsonObject::new(),
    };
    let body = serde_json::from_value::<JsonObject>(value)
        .map_err(|error| ProxyHookError::Other(error.to_string()))?;
    Ok(StreamChunk { body, kind, hidden })
}
