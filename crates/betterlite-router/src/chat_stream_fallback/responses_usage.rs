use std::collections::BTreeMap;

use betterlite_openai::api::responses_event_records::event_types::ResponseEvent;
use betterlite_openai::api::responses_event_records::records::{
    KnownResponseEvent, ResponsesAPIStreamingResponse,
};
use betterlite_openai::api::responses_objects::ResponseApiUsage;
use betterlite_openai::stream::chunk::Chunk;

use super::usage::partial_usage;

// Router._extract_partial_responses_usage: the token counts a failed Responses stream already reported.
#[must_use]
pub fn partial_responses_usage(
    collected_chat_completion_chunks: &[Chunk],
    completed_response: Option<&ResponsesAPIStreamingResponse>,
) -> Option<ResponseApiUsage> {
    if let Some(usage) = bridge_usage(collected_chat_completion_chunks) {
        return Some(usage);
    }
    terminal_usage(completed_response?).cloned()
}

// The bridge iterator's chat chunks through stream_chunk_builder, chat counts under Responses names.
fn bridge_usage(chunks: &[Chunk]) -> Option<ResponseApiUsage> {
    let usage = partial_usage(chunks)?;
    Some(ResponseApiUsage {
        input_tokens: i64::try_from(usage.prompt_tokens).ok()?,
        input_tokens_details: None,
        output_tokens: i64::try_from(usage.completion_tokens).ok()?,
        output_tokens_details: None,
        total_tokens: i64::try_from(usage.total_tokens).ok()?,
        cost: None,
        extra: BTreeMap::new(),
    })
}

// The native iterator's completed_response, read only for the three terminal events.
fn terminal_usage(stream_response: &ResponsesAPIStreamingResponse) -> Option<&ResponseApiUsage> {
    let ResponsesAPIStreamingResponse::Known(event) = stream_response else {
        return None;
    };
    let (KnownResponseEvent::ResponseCompleted(ResponseEvent { response, .. })
    | KnownResponseEvent::ResponseFailed(ResponseEvent { response, .. })
    | KnownResponseEvent::ResponseIncomplete(ResponseEvent { response, .. })) = event.as_ref()
    else {
        return None;
    };
    response.usage.as_ref()
}
