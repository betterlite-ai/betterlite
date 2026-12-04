use betterlite_models::decisions::Json;
use betterlite_models::usage_sum::{CompletionTokensDetails, PromptTokensDetails, Usage};
use betterlite_openai::stream::chunk::Logprobs;
use betterlite_vertex::gemini_candidates::choice::{Choice, Choices, Message, SpecificFields};
use betterlite_vertex::gemini_metadata::annotations::GroundingAnnotation;
use betterlite_vertex::gemini_response::complete::CompleteResponse;
use betterlite_vertex::gemini_response_parts::content::ThinkingBlock;
use betterlite_vertex::gemini_response_parts::media::{AudioPart, ImagePart};
use betterlite_vertex::gemini_response_parts::tools::{FunctionChunk, ToolCallChunk};
use jiff::Timestamp;
use serde::Serialize;
use serde_with::skip_serializing_none;

// LiteLLM's ModelResponse dump for a buffered Gemini answer: nulls drop at every level, the four vertex metadata
// lists stay even when empty, and a choice keeps the provider's own finish reason beside the mapped one.
#[skip_serializing_none]
#[derive(Serialize)]
struct WireResponse<'response> {
    id: &'response str,
    object: &'static str,
    created: i64,
    model: &'response str,
    choices: Vec<WireChoice<'response>>,
    usage: WireUsage,
    vertex_ai_grounding_metadata: Option<&'response [Json]>,
    vertex_ai_url_context_metadata: Option<&'response [Json]>,
    vertex_ai_safety_results: Option<&'response [Json]>,
    vertex_ai_citation_metadata: Option<&'response [Json]>,
    service_tier: Option<&'response str>,
}

#[skip_serializing_none]
#[derive(Serialize)]
struct WireChoice<'response> {
    finish_reason: &'response str,
    index: u32,
    message: WireMessage<'response>,
    logprobs: Option<&'response Logprobs>,
    provider_specific_fields: Option<WireNative<'response>>,
}

#[derive(Serialize)]
struct WireNative<'response> {
    native_finish_reason: &'response str,
}

#[skip_serializing_none]
#[derive(Serialize)]
struct WireMessage<'response> {
    role: &'static str,
    content: Option<&'response str>,
    tool_calls: Option<&'response [ToolCallChunk]>,
    function_call: Option<&'response FunctionChunk>,
    reasoning_content: Option<&'response str>,
    thinking_blocks: Option<&'response [ThinkingBlock]>,
    images: Option<&'response [ImagePart]>,
    audio: Option<&'response AudioPart>,
    annotations: Option<&'response [GroundingAnnotation]>,
    provider_specific_fields: Option<&'response SpecificFields>,
}

#[skip_serializing_none]
#[derive(Serialize)]
struct WireUsage {
    completion_tokens: i64,
    prompt_tokens: i64,
    total_tokens: i64,
    completion_tokens_details: Option<WireCompletionDetails>,
    prompt_tokens_details: Option<WirePromptDetails>,
}

#[skip_serializing_none]
#[derive(Serialize)]
struct WireCompletionDetails {
    text_tokens: Option<i64>,
    audio_tokens: Option<i64>,
    image_tokens: Option<i64>,
    video_tokens: Option<i64>,
    reasoning_tokens: Option<i64>,
    accepted_prediction_tokens: Option<i64>,
    rejected_prediction_tokens: Option<i64>,
}

#[skip_serializing_none]
#[derive(Serialize)]
struct WirePromptDetails {
    text_tokens: Option<i64>,
    audio_tokens: Option<i64>,
    image_tokens: Option<i64>,
    video_tokens: Option<i64>,
    cached_tokens: Option<i64>,
    web_search_requests: Option<i64>,
    google_maps_grounding_requests: Option<i64>,
    tool_use_tokens: Option<i64>,
}

pub(crate) fn complete(response: &CompleteResponse) -> Result<Vec<u8>, serde_json::Error> {
    let metadata = response.metadata.as_ref();
    let body = WireResponse {
        id: &response.id,
        object: "chat.completion",
        created: Timestamp::now().as_second(),
        model: &response.model,
        choices: choices(&response.choices),
        usage: usage(&response.usage),
        vertex_ai_grounding_metadata: metadata.map(|found| found.grounding_metadata.as_slice()),
        vertex_ai_url_context_metadata: metadata.map(|found| found.url_context_metadata.as_slice()),
        vertex_ai_safety_results: metadata.map(|found| found.safety_results.as_slice()),
        vertex_ai_citation_metadata: metadata.map(|found| found.citation_metadata.as_slice()),
        service_tier: response.service_tier.as_deref(),
    };
    serde_json::to_vec(&body)
}

fn choices(choices: &Choices) -> Vec<WireChoice<'_>> {
    let Choices::Complete(listed) = choices else {
        return Vec::new();
    };
    listed.iter().map(choice).collect()
}

fn choice(found: &Choice) -> WireChoice<'_> {
    WireChoice {
        finish_reason: found.finish_reason,
        index: found.index,
        message: message(&found.message),
        logprobs: found.logprobs.as_ref(),
        provider_specific_fields: found.native_finish_reason.as_deref().map(|native| WireNative {
            native_finish_reason: native,
        }),
    }
}

fn message(found: &Message) -> WireMessage<'_> {
    WireMessage {
        role: "assistant",
        content: found.content.as_deref(),
        tool_calls: found.tool_calls.as_deref(),
        function_call: found.function_call.as_ref(),
        reasoning_content: found.reasoning_content.as_deref(),
        thinking_blocks: found.thinking_blocks.as_deref(),
        images: found.images.as_deref(),
        audio: found.audio.as_ref(),
        annotations: found.annotations.as_deref(),
        provider_specific_fields: found.provider_specific_fields.as_ref(),
    }
}

fn usage(found: &Usage) -> WireUsage {
    WireUsage {
        completion_tokens: found.completion_tokens,
        prompt_tokens: found.prompt_tokens,
        total_tokens: found.total_tokens,
        completion_tokens_details: found.completion_tokens_details.as_ref().map(completion_details),
        prompt_tokens_details: found.prompt_tokens_details.as_ref().map(prompt_details),
    }
}

fn completion_details(details: &CompletionTokensDetails) -> WireCompletionDetails {
    WireCompletionDetails {
        text_tokens: details.text_tokens,
        audio_tokens: details.audio_tokens,
        image_tokens: details.image_tokens,
        video_tokens: details.video_tokens,
        reasoning_tokens: details.reasoning_tokens,
        accepted_prediction_tokens: details.accepted_prediction_tokens,
        rejected_prediction_tokens: details.rejected_prediction_tokens,
    }
}

fn prompt_details(details: &PromptTokensDetails) -> WirePromptDetails {
    WirePromptDetails {
        text_tokens: details.text_tokens,
        audio_tokens: details.audio_tokens,
        image_tokens: details.image_tokens,
        video_tokens: details.video_tokens,
        cached_tokens: details.cached_tokens,
        web_search_requests: details.web_search_requests,
        google_maps_grounding_requests: details.google_maps_grounding_requests,
        tool_use_tokens: details.tool_use_tokens,
    }
}
