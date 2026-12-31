use super::provider::Attempt;
use super::transport::RecordingClient;
use async_trait::async_trait;
use betterlite_core::operation::image_edit::{
    ImageEditCall as EditPort, ImageEditFiles, ImageEditResult,
};
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_openai::api::image_contracts::records::ImageParams;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_provider::studio_dispatch::MODEL_PREFIX;
use betterlite_provider::studio_dispatch::media;
use std::borrow::Borrow;
use std::sync::Arc;

use super::success::now_seconds;
use super::{ImageCalls, edit_providers, error};

#[async_trait]
impl EditPort for ImageCalls {
    async fn edit(
        &self,
        deployment: ChatDeployment,
        prompt: Option<&str>,
        files: ImageEditFiles<'_>,
        options: &ImageParams,
    ) -> Result<ImageEditResult, ImageRouteFailure> {
        Attempt {
            calls: self,
            client: RecordingClient {
                inner: self.executor.client.clone(),
                record: Arc::default(),
            },
        }
        .edit(deployment, prompt, files, options)
        .await
    }
}

#[async_trait]
impl<C: Borrow<ImageCalls> + Send + Sync> EditPort for Attempt<C> {
    async fn edit(
        &self,
        deployment: ChatDeployment,
        prompt: Option<&str>,
        files: ImageEditFiles<'_>,
        options: &ImageParams,
    ) -> Result<ImageEditResult, ImageRouteFailure> {
        let calls = self.calls.borrow();
        // litellm.aimage_edit takes image as a required argument, so a form without one fails here
        let Some(image) = files.image else {
            return Err(ImageRouteFailure::plain(
                500,
                Some("internal_server_error"),
                "aimage_edit() missing 1 required positional argument: 'image'",
            ));
        };
        let Some(model) = deployment.litellm_model.strip_prefix(MODEL_PREFIX) else {
            let port = (calls, &self.client);
            return edit_providers::edit(port, &deployment, prompt, files, options).await;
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
            &self.client,
            &calls.executor.vertex_dispatch_settings,
            &input,
            input.timeout,
        )
        .await
        .map_err(|failure| error::provider_failure(failure.status, failure.message))?;
        Ok(ImageEditResult { reply, body })
    }
}
