use std::borrow::Borrow;

use async_trait::async_trait;
use betterlite_core::operation::image_edit::{
    ImageEditCall as EditPort, ImageEditFiles, ImageEditResult,
};
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_logging::{logging_pre_post::context::LogContext, logging_state::LoggingState};
use betterlite_openai::api::image_contracts::records::ImageParams;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_provider::api::image_contracts::edit::BaseImageEditConfig;
use betterlite_provider::api::image_edit_http::asynchronous::async_image_edit_handler;
use betterlite_provider::api::image_edit_http::error::ImageEditHttpError;
use betterlite_provider::api::image_edit_http::service;
use betterlite_provider::studio_dispatch::{MODEL_PREFIX, media};

use super::provider::Attempt;
use super::success::now_seconds;
use super::transport::RecordingClient;
use super::{ImageCalls, edit_providers, error};
use crate::api::responses_read_routes::processor::ServerProcessor;

async fn studio_edit(
    calls: &ImageCalls,
    input: &media::StudioImageEditInput<'_>,
    transport: &RecordingClient,
) -> Result<ImageEditResult, ImageRouteFailure> {
    let settings = &calls.executor.vertex_dispatch_settings;
    let (reply, body) = media::image_answer(transport, settings, input, input.timeout)
        .await
        .map_err(|failure| error::provider_failure(failure.status, failure.message))?;
    Ok(ImageEditResult { reply, body })
}

// The SDK adapter returns only the response. OpenRouter also needs the projected headers and typed failures.
pub(super) async fn edit_http<Config>(
    (calls, client): (&ImageCalls, &RecordingClient),
    config: &Config,
    call: &service::ImageEditCall<'_>,
    state: &mut LoggingState,
) -> Result<service::ImageEditOutcome, ImageEditHttpError<Config::Error>>
where
    Config: BaseImageEditConfig,
{
    let deps = service::ImageEditDeps {
        config,
        source: client,
        supplied: None,
    };
    let env = ServerProcessor::env(&calls.executor.redactor);
    let mut log = LogContext {
        state: &mut *state,
        env: &env,
    };
    let outcome = async_image_edit_handler(&deps, call, &mut log).await;
    client.carry(state);
    outcome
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
        let call = Attempt {
            calls: self,
            client: RecordingClient::from(self),
        };
        call.edit(deployment, prompt, files, options).await
    }
}

#[async_trait]
impl<Calls> EditPort for Attempt<Calls>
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
        let studio = deployment.litellm_model.strip_prefix(MODEL_PREFIX);
        if let Some(model) = studio {
            let params = calls.studio_options(options, files.mask.is_some())?;
            let input = media::StudioImageEditInput {
                model,
                prompt,
                images: image.iter().map(|file| file.content.clone()).collect(),
                optional_params: &params,
                api_key: deployment.api_key.as_ref(),
                api_base: (!deployment.api_base.is_empty()).then_some(deployment.api_base.as_str()),
                created: now_seconds(),
                timeout: deployment.timeout,
            };
            return studio_edit(calls, &input, &self.client).await;
        }
        let port = (calls, &self.client);
        let (result, metadata) =
            edit_providers::edit(port, &deployment, prompt, files, options).await?;
        self.client.record_image(metadata);
        Ok(result)
    }
}
