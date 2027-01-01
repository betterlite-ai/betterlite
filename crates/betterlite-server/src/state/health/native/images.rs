use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::image_edit::{ImageEditCall as Edit, ImageEditFiles};
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::image_edits::file::ImageEditFile;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_wrapper::error::field_error;
use betterlite_sdk::completion_request::ports::ProviderLookup;
use betterlite_server_management::health_probe_modes::calls::{
    HealthProbeReply, ImageEditCall, ProbeCall,
};
use betterlite_server_management::health_probe_modes::error::HealthProbeError;
use betterlite_server_ops::health_native_backend::seams::{
    ImageEditProbeCall, ImageGenerationProbeCall,
};
use secrecy::SecretString;

use crate::api::image_routes::transport::RecordingClient;
use crate::app::inference::completion_target::Client;
use crate::app::inference::router_calls::{RouterCalls, router_calls};
use crate::state::ServerState;

use super::sdk::SdkProbes;
use super::{json_reply, status_failure, unclassified};

mod tests;

fn image_parts(
    server: &Arc<ServerState>,
    fields: &JsonObject,
    key: Option<&SecretString>,
) -> Result<(ChatDeployment, RouterCalls), HealthProbeError> {
    let chat = server.chat_calls().map_err(unclassified)?;
    let client = Client::over_calls(server, chat);
    let deployment = client
        .deployment(&ProviderLookup {
            model: text(fields, "model")
                .ok_or_else(|| unclassified(field_error("model", "text")))?,
            api_key: key,
            api_base: text(fields, "api_base"),
            custom_llm_provider: text(fields, "custom_llm_provider"),
        })
        .map_err(unclassified)?;
    let calls = router_calls(server).map_err(unclassified)?;
    Ok((deployment, calls))
}

fn image_reply(
    result: Result<Json, ImageRouteFailure>,
) -> Result<HealthProbeReply, HealthProbeError> {
    result
        .map(|body| json_reply(&body))
        .map_err(|error| status_failure(error.status, DispatchError::from(error)))
}

#[async_trait]
impl ImageGenerationProbeCall for SdkProbes {
    async fn generate(&self, call: ProbeCall) -> Result<HealthProbeReply, HealthProbeError> {
        if text(&call.parameters, "prompt").is_none() {
            return Err(unclassified(field_error("prompt", "text")));
        }
        let (deployment, calls) =
            image_parts(&self.server()?, &call.parameters, call.api_key.as_ref())?;
        let provider = &calls.images.provider;
        let client = RecordingClient::from(provider.calls.as_ref());
        image_reply(Box::pin(provider.send(&deployment, &call.parameters, None, client)).await)
    }
}

#[async_trait]
impl ImageEditProbeCall for SdkProbes {
    async fn edit(&self, call: ImageEditCall) -> Result<HealthProbeReply, HealthProbeError> {
        let (deployment, calls) =
            image_parts(&self.server()?, &call.parameters, call.api_key.as_ref())?;
        let uploads = [ImageEditFile {
            content: call.image,
            name: None,
        }];
        let files = ImageEditFiles {
            image: Some(&uploads),
            mask: None,
        };
        let response = calls
            .images
            .provider
            .calls
            .edit(deployment, Some(call.prompt), files, &call.parameters)
            .await;
        image_reply(response.map(|result| result.body))
    }
}
