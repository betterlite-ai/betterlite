use async_trait::async_trait;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::image_edit::{ImageEditCall as _, ImageEditFiles};
use betterlite_models::model_registration::JsonObject;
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
use crate::app::inference::router_calls::router_calls;

use super::sdk::SdkProbes;
use super::{json_reply, status_failure, unclassified};

mod tests;

impl SdkProbes {
    async fn image_probe(
        &self,
        fields: &JsonObject,
        key: Option<&SecretString>,
        edit: Option<(&str, ImageEditFiles<'_>)>,
    ) -> Result<HealthProbeReply, HealthProbeError> {
        let server = self.server()?;
        let chat = server.chat_calls().map_err(unclassified)?;
        let deployment = Client::over_calls(&server, chat)
            .deployment(&ProviderLookup {
                model: text(fields, "model")
                    .ok_or_else(|| unclassified(field_error("model", "text")))?,
                api_key: key,
                api_base: text(fields, "api_base"),
                custom_llm_provider: text(fields, "custom_llm_provider"),
            })
            .map_err(unclassified)?;
        let calls = router_calls(&server).map_err(unclassified)?;
        let provider = &calls.images.provider;
        let result = if let Some((prompt, files)) = edit {
            provider
                .calls
                .edit(deployment, Some(prompt), files, fields)
                .await
                .map(|response| response.body)
        } else {
            let transport = RecordingClient::from(provider.calls.as_ref());
            Box::pin(provider.send(&deployment, fields, None, transport)).await
        };
        result
            .map(|body| json_reply(&body))
            .map_err(|error| status_failure(error.status, DispatchError::from(error)))
    }
}

#[async_trait]
impl ImageGenerationProbeCall for SdkProbes {
    async fn generate(&self, call: ProbeCall) -> Result<HealthProbeReply, HealthProbeError> {
        if text(&call.parameters, "prompt").is_none() {
            return Err(unclassified(field_error("prompt", "text")));
        }
        self.image_probe(&call.parameters, call.api_key.as_ref(), None)
            .await
    }
}

#[async_trait]
impl ImageEditProbeCall for SdkProbes {
    async fn edit(&self, call: ImageEditCall) -> Result<HealthProbeReply, HealthProbeError> {
        let uploads = [ImageEditFile {
            content: call.image,
            name: None,
        }];
        let files = ImageEditFiles {
            image: Some(&uploads),
            mask: None,
        };
        self.image_probe(
            &call.parameters,
            call.api_key.as_ref(),
            Some((call.prompt, files)),
        )
        .await
    }
}
