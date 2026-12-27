use betterlite_core::operation::image_generation::{ImageGenerationResult, ImageRouteFailure};
use betterlite_models::decisions::Json;
use betterlite_openai::api::image_contracts::records::ImageResponse;
use betterlite_openai::image_generation::reply::{
    ImageDatum, ImageGenerationReply, ImageUsage, ImageUsageDetails,
};
use indexmap::IndexMap;

use super::super::error;

// the ImageResponse a provider config filled, dumped the way the proxy answers it; the SDK's own fields stay unset
pub(in crate::api::image_routes) fn generated(
    response: ImageResponse,
) -> Result<ImageGenerationResult, ImageRouteFailure> {
    let usage = response.usage.unwrap_or_default();
    let reply = ImageGenerationReply {
        created: response.created,
        data: response
            .data
            .unwrap_or_default()
            .into_iter()
            .map(|image| ImageDatum {
                b64_json: image.b64_json,
                url: image.url,
                revised_prompt: image.revised_prompt,
                provider_specific_fields: None,
            })
            .collect(),
        usage: ImageUsage {
            input_tokens: usage.input_tokens,
            input_tokens_details: ImageUsageDetails {
                image_tokens: usage.input_tokens_details.image_tokens,
                text_tokens: usage.input_tokens_details.text_tokens,
            },
            output_tokens: usage.output_tokens,
            total_tokens: usage.total_tokens,
            prompt_tokens: None,
            completion_tokens: None,
            extra: IndexMap::new(),
        },
        background: None,
        quality: None,
        output_format: None,
        size: None,
    };
    answered(reply)
}

// a reply the arm decoded itself, dumped the way the proxy answers it
pub(in crate::api::image_routes) fn answered(
    reply: ImageGenerationReply,
) -> Result<ImageGenerationResult, ImageRouteFailure> {
    let body: Json = serde_json::to_value(&reply)
        .and_then(serde_json::from_value)
        .map_err(|source| error::provider_failure(500, source.to_string()))?;
    Ok(ImageGenerationResult { reply, body })
}
