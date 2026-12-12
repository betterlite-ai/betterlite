use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_core::api::studio_bindings::image::{
    ImageGenerationRequest as BindingRequest, NativeImageCall, StudioImageGeneration as _,
};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::decisions::Json;
use betterlite_openai::api::image_contracts::records::ImageInputTokens;
use betterlite_openai::image_generation::reply::{
    ImageDatum, ImageGenerationReply, ImageUsage, ImageUsageDetails,
};
use betterlite_vertex::studio_image_generation::error::StudioImageError;
use betterlite_vertex::studio_image_generation::response::ImageGenerationResponse;
// ast-grep-ignore: no-long-names
use betterlite_vertex::studio_image_generation::response::transform_image_generation_response;
use betterlite_vertex::studio_image_generation::settings::{
    DEFAULT_API_BASE as IMAGE_DEFAULT_BASE, Settings as ImageSettings,
};
use betterlite_vertex::studio_image_generation::usage::ImageGenerationUsage as StudioImageUsage;
use betterlite_vertex::vertex_gemini_images::response::GeneratedImage;
use indexmap::IndexMap;
use serde_json::Number;

use super::super::native::image::GeminiImages;
use super::{StudioFailure, StudioImageInput, StudioImageOperation, bounded, to_wire};

impl<'request> StudioImageOperation for StudioImageInput<'request> {
    fn image_call(
        &self,
        settings: &VertexDispatchSettings,
    ) -> Result<NativeImageCall, StudioFailure> {
        let adapter = GeminiImages {
            settings: image_settings(settings),
        };
        adapter
            .generate(&BindingRequest {
                model: self.model.to_owned(),
                prompt: self.prompt.to_owned(),
                optional_params: to_wire(self.optional_params)?,
                api_key: self.api_key.cloned(),
                api_base: image_api_base(settings, self.api_base).map(str::to_owned),
                image_size_support: None,
            })
            .map_err(|error| StudioFailure::binding(&error))
    }

    fn image_reply(
        &self,
        response: &UpstreamResponse,
    ) -> Result<ImageGenerationReply, StudioFailure> {
        if !(200..300).contains(&response.status) {
            return Err(StudioFailure::upstream(response.status, &response.body));
        }
        // ast-grep-ignore: no-long-names
        let generated = transform_image_generation_response(self.model, response);
        let transformed = generated.map_err(|error| image_transform_failure(&error))?;
        Ok(reply_body(self.created, transformed))
    }
}

// GoogleImageGenConfig reads GEMINI_API_KEY alone; the environment key may be GOOGLE_API_KEY.
pub(super) fn image_settings(settings: &VertexDispatchSettings) -> ImageSettings {
    ImageSettings {
        gemini_api_key: None,
        api_base: settings
            .gemini_api_base
            .clone()
            .unwrap_or_else(|| String::from(IMAGE_DEFAULT_BASE)),
    }
}

// litellm.api_base follows the call's own base; GEMINI_API_BASE and the default live in the settings.
pub(super) fn image_api_base<'base>(
    settings: &'base VertexDispatchSettings,
    given: Option<&'base str>,
) -> Option<&'base str> {
    given
        .filter(|base| !base.is_empty())
        .or(settings.generic_api_base.as_deref())
}

// A body that does not parse keeps the provider's status; a 2xx one is not a route status, so it falls back to 500.
fn image_transform_failure(error: &StudioImageError) -> StudioFailure {
    match error.upstream_answer() {
        Some((status, _headers)) => StudioFailure {
            status: bounded(status),
            message: error.to_string(),
        },
        None => StudioFailure::internal(error.to_string()),
    }
}

// ImageResponse always carries created and usage, and an ImageDatum carries all four of its fields.
pub(super) fn reply_body(
    created: i64,
    transformed: ImageGenerationResponse,
) -> ImageGenerationReply {
    ImageGenerationReply {
        created,
        data: transformed.data.into_iter().map(image_datum).collect(),
        usage: transformed
            .usage
            .as_ref()
            .map_or_else(ImageUsage::default, image_usage),
        background: None,
        quality: None,
        output_format: None,
        size: None,
    }
}

fn image_datum(image: GeneratedImage) -> ImageDatum {
    ImageDatum {
        b64_json: image.b64_json,
        url: image.url,
        revised_prompt: image.revised_prompt,
        provider_specific_fields: image.provider_specific_fields.map(|fields| {
            IndexMap::from([(
                String::from("thought_signature"),
                Json::Text(fields.thought_signature),
            )])
        }),
    }
}

// ImageUsage is extra="allow", so the three detail maps and the search count ride beside its four fields.
fn image_usage(usage: &StudioImageUsage) -> ImageUsage {
    let mut extra = IndexMap::new();
    extra.insert(
        String::from("prompt_tokens_details"),
        token_details(&usage.prompt_tokens_details),
    );
    extra.insert(
        String::from("completion_tokens_details"),
        token_details(&usage.completion_tokens_details),
    );
    extra.insert(
        String::from("output_tokens_details"),
        token_details(&usage.output_tokens_details),
    );
    if let Some(search) = usage.web_search_requests {
        extra.insert(
            String::from("web_search_requests"),
            Json::Number(Number::from(search)),
        );
    }
    ImageUsage {
        input_tokens: usage.input_tokens,
        input_tokens_details: ImageUsageDetails {
            image_tokens: usage.input_tokens_details.image_tokens,
            text_tokens: usage.input_tokens_details.text_tokens,
        },
        output_tokens: usage.output_tokens,
        total_tokens: usage.total_tokens,
        prompt_tokens: Some(usage.prompt_tokens),
        completion_tokens: Some(usage.completion_tokens),
        extra,
    }
}

fn token_details(details: &ImageInputTokens) -> Json {
    Json::Object(IndexMap::from([
        (
            String::from("image_tokens"),
            Json::Number(Number::from(details.image_tokens)),
        ),
        (
            String::from("text_tokens"),
            Json::Number(Number::from(details.text_tokens)),
        ),
    ]))
}
