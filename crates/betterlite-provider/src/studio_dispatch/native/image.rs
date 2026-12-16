use std::collections::BTreeMap;

use betterlite_core::api::studio_bindings::error::StudioBindingError;
use betterlite_core::api::studio_bindings::image::{
    ImageEditRequest, ImageGenerationRequest, MimeOf, NativeImageCall, StudioImageEdit,
    StudioImageGeneration,
};
use betterlite_prompts::arguments::json::Object;
use betterlite_vertex::studio_image_edit::options as edit_options;
use betterlite_vertex::studio_image_edit::request::{EditImages, transform_image_edit_request};
use betterlite_vertex::studio_image_edit::url as edit_url;
use betterlite_vertex::studio_image_generation::environment::validate_environment;
use betterlite_vertex::studio_image_generation::options as generation_options;
use betterlite_vertex::studio_image_generation::request::transform_image_generation_request; // ast-grep-ignore: no-long-names
use betterlite_vertex::studio_image_generation::settings::Settings;
use betterlite_vertex::studio_image_generation::url as generation_url;
use betterlite_vertex::vertex_gemini_edit::request::GeminiEditFile;

// B998/B1350's generation and B999/B1351's edit, reachable as the core Studio image capabilities.
#[derive(Clone, Debug, Default)]
pub struct GeminiImages {
    pub settings: Settings,
}

impl StudioImageGeneration for GeminiImages {
    fn generate(
        &self,
        request: &ImageGenerationRequest,
    ) -> Result<NativeImageCall, StudioBindingError> {
        let headers =
            validate_environment(&BTreeMap::new(), request.api_key.as_ref(), &self.settings)
                .map_err(|source| StudioBindingError::Credential {
                    source: Box::new(source),
                })?;
        let mapped = generation_options::map_openai_params(
            &request.optional_params,
            &Object::new(),
            &request.model,
            request.image_size_support,
        )
        .map_err(|source| StudioBindingError::Parameters {
            source: Box::new(source),
        })?;
        // ast-grep-ignore: no-long-names
        let body = transform_image_generation_request(
            &request.model,
            &request.prompt,
            &mapped,
            request.image_size_support,
        )
        .map_err(|source| StudioBindingError::Request {
            source: Box::new(source),
        })?;
        Ok(NativeImageCall {
            url: generation_url::complete_url(
                &request.model,
                request.api_base.as_deref(),
                &self.settings,
            ),
            headers,
            body: serde_json::to_vec(&body)
                .map_err(|source| StudioBindingError::Encode { source })?,
        })
    }
}

impl StudioImageEdit for GeminiImages {
    fn edit_with_reader(
        &self,
        request: &ImageEditRequest,
        mime_of: MimeOf<'_>,
    ) -> Result<NativeImageCall, StudioBindingError> {
        let headers =
            validate_environment(&BTreeMap::new(), request.api_key.as_ref(), &self.settings)
                .map_err(|source| StudioBindingError::Credential {
                    source: Box::new(source),
                })?;
        let mapped = edit_options::map_openai_params(&request.optional_params, &request.model)
            .map_err(|source| StudioBindingError::Parameters {
                source: Box::new(source),
            })?;
        let records: Vec<Option<GeminiEditFile<'_>>> = request
            .images
            .iter()
            .map(|image| Some(GeminiEditFile::Bytes(image.as_slice())))
            .collect();
        let mut images = EditImages::Many(records);
        let (body, _files) = transform_image_edit_request(
            &request.model,
            request.prompt.as_deref(),
            Some(&mut images),
            &mapped,
            mime_of,
        )
        .map_err(|source| StudioBindingError::Request {
            source: Box::new(source),
        })?;
        Ok(NativeImageCall {
            url: edit_url::complete_url(
                &request.model,
                request.api_base.as_deref(),
                &self.settings,
            ),
            headers,
            body: serde_json::to_vec(&body)
                .map_err(|source| StudioBindingError::Encode { source })?,
        })
    }
}
