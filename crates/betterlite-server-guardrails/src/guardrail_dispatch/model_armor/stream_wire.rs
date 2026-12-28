mod applied;
mod assembly;
mod emit;
mod errors;
mod output;

use std::future::{Future, ready};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::model_armor::streams::assembly::Assembly;
use betterlite_core::guardrails::model_armor::streams::chunk::Chunk;
use betterlite_core::guardrails::model_armor::streams::errors::HttpError;
use betterlite_core::guardrails::model_armor::streams::surface::Surface;
use betterlite_core::guardrails::model_armor::streams::wire::{
    OutputParts, ScanFailure, StreamWire,
};
use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_guardrails::anthropic_sse::error::AnthropicSseError;
use betterlite_guardrails::anthropic_sse::error_frames::anthropic_sse_error_frames;
use betterlite_guardrails::anthropic_sse::is_anthropic_sse_stream::is_anthropic_sse_stream;
use betterlite_guardrails::anthropic_sse::is_sse_error_stream::is_sse_error_stream;
use betterlite_guardrails::model_armor::config::ModelArmorGuardrail;
use betterlite_guardrails::model_armor::decisions::model_response::{
    ResponseContentError, extract_content_from_response,
};
use betterlite_guardrails::model_armor::decisions::wire::SanitizeResponse;
use betterlite_guardrails::model_armor::decisions::{
    build_block_error_detail, build_logging_response, get_sanitized_content, has_deidentify_match,
    should_block_content,
};
use betterlite_guardrails::model_armor::transport::ModelArmorTransport;
use betterlite_guardrails::model_armor::transport::error::{ArmorCallError, TransportError};
use betterlite_guardrails::model_armor::transport::wire::Source;

use super::call_response;
use super::tokens::VertexArmorTokens;
use super::tokens::error::ArmorTokenError;

#[derive(Debug, thiserror::Error)]
pub(super) enum StreamFailure {
    #[error(transparent)]
    Transport(#[from] TransportError<ArmorTokenError>),
    #[error(transparent)]
    ResponseContent(#[from] ResponseContentError),
    #[error(transparent)]
    Anthropic(#[from] AnthropicSseError),
    #[error("the guardrail stream item cannot be encoded")]
    Json {
        #[source]
        source: serde_json::Error,
    },
    #[error("the sanitized response has no chat message to replay as a stream chunk")]
    NotAChatResponse,
}

pub(super) struct ArmorStreamWire<'wire> {
    guardrail: &'wire ModelArmorGuardrail,
    transport: &'wire ModelArmorTransport<VertexArmorTokens>,
    created: i64,
    next_output_index: AtomicUsize,
}

impl<'wire> ArmorStreamWire<'wire> {
    pub(super) fn new(
        guardrail: &'wire ModelArmorGuardrail,
        transport: &'wire ModelArmorTransport<VertexArmorTokens>,
        now: SystemTime,
    ) -> Self {
        Self {
            guardrail,
            transport,
            created: i64::try_from(now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs())
                .unwrap_or(i64::MAX),
            next_output_index: AtomicUsize::new(0),
        }
    }
}

pub(super) fn from_stream_item(item: StreamItem) -> Chunk {
    match item {
        StreamItem::Json(value) => Chunk::Json(value),
        StreamItem::Bytes(bytes) => Chunk::Bytes(bytes),
    }
}

pub(super) fn to_stream_item(chunk: Chunk) -> StreamItem {
    match chunk {
        Chunk::Json(value) => StreamItem::Json(value),
        Chunk::Bytes(bytes) => StreamItem::Bytes(bytes),
    }
}

fn verdict(armor: &GuardrailValue) -> SanitizeResponse {
    serde_json::to_string(armor)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

impl StreamWire for ArmorStreamWire<'_> {
    type Failure = StreamFailure;

    fn is_anthropic_sse(&self, chunks: &[Chunk]) -> bool {
        let items: Vec<StreamItem> = chunks.iter().cloned().map(to_stream_item).collect();
        is_anthropic_sse_stream(&items)
    }

    fn is_sse_error(&self, chunks: &[Chunk]) -> bool {
        let items: Vec<StreamItem> = chunks.iter().cloned().map(to_stream_item).collect();
        is_sse_error_stream(&items)
    }

    fn assemble_chat(&self, chunks: &[Chunk]) -> impl Future<Output = Option<Assembly>> + Send {
        ready(assembly::assemble_chat(chunks, self.created))
    }

    async fn assemble_anthropic(&self, chunks: &[Chunk]) -> Option<Assembly> {
        assembly::assemble_anthropic(chunks, self.created).await
    }

    fn model_text(&self, body: &GuardrailValue) -> Result<String, StreamFailure> {
        let response = call_response::parse(body);
        extract_content_from_response(&response).map_err(StreamFailure::ResponseContent)
    }

    fn output_parts(&self, item: &GuardrailValue) -> OutputParts {
        let index = self.next_output_index.fetch_add(1, Ordering::Relaxed);
        output::output_parts(item, index)
    }

    async fn scan(&self, content: &str) -> Result<GuardrailValue, ScanFailure<StreamFailure>> {
        match self
            .transport
            .make_model_armor_request(Some(content), Source::ModelResponse, None)
            .await
        {
            Ok(armor) => Ok(armor.body),
            Err(ArmorCallError::Api(error)) => Err(ScanFailure::Api {
                detail: error.detail,
            }),
            Err(ArmorCallError::Transport(error)) => {
                Err(ScanFailure::Unexpected(StreamFailure::Transport(error)))
            }
        }
    }

    fn should_block(&self, armor: &GuardrailValue, allow_sanitization: bool) -> bool {
        should_block_content(&verdict(armor), allow_sanitization)
    }

    fn sanitized_content(&self, armor: &GuardrailValue) -> Option<String> {
        get_sanitized_content(&verdict(armor))
    }

    fn has_deidentify(&self, armor: &GuardrailValue) -> bool {
        has_deidentify_match(&verdict(armor))
    }

    fn logging_response(&self, armor: &GuardrailValue) -> GuardrailValue {
        build_logging_response(armor, self.guardrail.sanitize_error_detail)
    }

    fn block_detail(&self, message: &str, armor: &GuardrailValue) -> GuardrailValue {
        let detail = build_block_error_detail(message, armor, self.guardrail.sanitize_error_detail);
        GuardrailValue::Object(detail.into_iter().collect())
    }

    fn emit_sanitized(
        &self,
        surface: Surface,
        body: &GuardrailValue,
    ) -> Result<Vec<Chunk>, StreamFailure> {
        emit::emit_sanitized(surface, body)
    }

    fn anthropic_error_frames(&self, message: &str) -> Result<Vec<Chunk>, StreamFailure> {
        let frames = anthropic_sse_error_frames(message).map_err(StreamFailure::Anthropic)?;
        Ok(frames.into_iter().map(Chunk::Bytes).collect())
    }

    fn responses_error_items(&self, error: &HttpError) -> Option<Vec<Chunk>> {
        errors::responses_items(error)
    }

    fn applied_guardrail(&self, data: &mut RequestData, guardrail_name: &str) {
        applied::record(data, guardrail_name);
    }
}
