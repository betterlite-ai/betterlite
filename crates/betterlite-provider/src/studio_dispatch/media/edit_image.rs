use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_core::api::studio_bindings::image::{
    ImageEditRequest as BindingEditRequest, NativeImageCall, StudioImageEdit as _,
};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_openai::image_generation::reply::ImageGenerationReply;
use betterlite_vertex::studio_image_edit::response::transform_image_edit_response;

use super::super::native::image::GeminiImages;
use super::image::{image_api_base, image_settings, reply_body};
use super::{StudioFailure, StudioImageEditInput, StudioImageOperation, to_wire};

impl<'request> StudioImageOperation for StudioImageEditInput<'request> {
    fn image_call(
        &self,
        settings: &VertexDispatchSettings,
    ) -> Result<NativeImageCall, StudioFailure> {
        let adapter = GeminiImages {
            settings: image_settings(settings),
        };
        adapter
            .edit(&BindingEditRequest {
                model: self.model.to_owned(),
                prompt: self.prompt.map(str::to_owned),
                images: self.images.clone(),
                optional_params: to_wire(self.optional_params)?,
                api_key: self.api_key.cloned(),
                api_base: image_api_base(settings, self.api_base).map(str::to_owned),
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
        // a transform failure on a 2xx reply is LiteLLM's local error, which the proxy answers as a 500
        let transformed = transform_image_edit_response(response)
            .map_err(|error| StudioFailure::internal(error.to_string()))?;
        Ok(reply_body(self.created, transformed))
    }
}
