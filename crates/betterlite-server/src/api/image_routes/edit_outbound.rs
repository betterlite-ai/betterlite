use std::borrow::Borrow;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_core::operation::image_edit::{
    ImageEditCall as EditPort, ImageEditFiles, ImageEditResult,
};
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_openai::api::image_contracts::records::{ImageFile, ImageParams};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::image_edits::file::ImageEditFile;
use betterlite_provider::studio_dispatch::MODEL_PREFIX;
use betterlite_provider::studio_dispatch::media;

use super::success::now_seconds;
use super::{ImageCalls, edit_providers, error};

// a form upload as image_edit receives it: the bytes the route read, under the name the form gave
pub(super) fn uploaded(file: &ImageEditFile) -> ImageFile {
    ImageFile {
        filename: file.name.clone(),
        content: file.content.clone(),
        content_type: None,
    }
}

// Dispatch returns only the edit body and parsed reply. Each HTTP call keeps its own provider headers.
pub(super) struct EditCall<Calls = Arc<ImageCalls>> {
    pub(super) calls: Calls,
    pub(super) headers: Mutex<AdditionalHeaders>,
}

#[async_trait]
impl EditPort for ImageCalls {
    async fn edit(
        &self,
        deployment: ChatDeployment,
        prompt: Option<&str>,
        files: ImageEditFiles<'_>,
        options: &ImageParams,
    ) -> Result<ImageEditResult, ImageRouteFailure> {
        let call = EditCall {
            calls: self,
            headers: Mutex::new(AdditionalHeaders::new()),
        };
        call.edit(deployment, prompt, files, options).await
    }
}

#[async_trait]
impl<Calls> EditPort for EditCall<Calls>
where
    Calls: Borrow<ImageCalls> + Send + Sync,
{
    async fn edit(
        &self,
        deployment: ChatDeployment,
        prompt: Option<&str>,
        files: ImageEditFiles<'_>,
        options: &ImageParams,
    ) -> Result<ImageEditResult, ImageRouteFailure> {
        // litellm.aimage_edit takes image as a required argument, so a form without one fails here
        let Some(image) = files.image else {
            return Err(ImageRouteFailure::plain(
                500,
                Some("internal_server_error"),
                "aimage_edit() missing 1 required positional argument: 'image'",
            ));
        };
        let calls = self.calls.borrow();
        let Some(model) = deployment.litellm_model.strip_prefix(MODEL_PREFIX) else {
            let (result, metadata) =
                edit_providers::edit(calls, &deployment, prompt, files, options).await?;
            *self.headers.lock().unwrap_or_else(PoisonError::into_inner) =
                metadata.additional_headers;
            return Ok(result);
        };
        let input = media::StudioImageEditInput {
            model,
            prompt,
            images: image.iter().map(|file| file.content.clone()).collect(),
            optional_params: options,
            api_key: deployment.api_key.as_ref(),
            api_base: (!deployment.api_base.is_empty()).then_some(deployment.api_base.as_str()),
            created: now_seconds(),
            timeout: deployment.timeout,
        };
        let (reply, body) = media::image_answer(
            &calls.executor.client,
            &calls.executor.vertex_dispatch_settings,
            &input,
            input.timeout,
        )
        .await
        .map_err(|failure| error::provider_failure(failure.status, failure.message))?;
        Ok(ImageEditResult { reply, body })
    }
}
