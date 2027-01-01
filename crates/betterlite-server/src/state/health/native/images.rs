use std::sync::{Arc, Weak};

use async_trait::async_trait;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::image_edit::{ImageEditCall as Edit, ImageEditFiles};
use betterlite_core::operation::image_generation::{ImageGenerationCall, ImageRouteFailure};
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

use crate::api::image_routes::{ImageCalls, operations::GenerationSetup};
use crate::api::rerank_routes::direct::environment;
use crate::app::inference::completion_target::Client;
use crate::state::ServerState;

use super::{Unavailable, json_reply, status_failure, unclassified};

mod tests;

pub(super) struct Images {
    server: Weak<ServerState>,
    calls: ImageCalls,
}

impl From<&Arc<ServerState>> for Images {
    fn from(server: &Arc<ServerState>) -> Self {
        Self {
            server: Arc::downgrade(server),
            calls: ImageCalls {
                executor: Arc::clone(&server.executor),
                generation: GenerationSetup::new(
                    &server.config,
                    environment(server),
                    server.shared.live_secrets.clone(),
                    server.shared.aws_credentials.clone(),
                ),
            },
        }
    }
}

impl Images {
    fn deployment(
        &self,
        fields: &JsonObject,
        key: Option<&SecretString>,
    ) -> Result<ChatDeployment, HealthProbeError> {
        let server = self
            .server
            .upgrade()
            .ok_or_else(|| unclassified(Unavailable("image")))?;
        let calls = server.chat_calls().map_err(unclassified)?;
        let client = Client::over_calls(&server, calls);
        client
            .deployment(&ProviderLookup {
                model: text(fields, "model")
                    .ok_or_else(|| unclassified(field_error("model", "text")))?,
                api_key: key,
                api_base: text(fields, "api_base"),
                custom_llm_provider: text(fields, "custom_llm_provider"),
            })
            .map_err(unclassified)
    }
}

fn image_reply(
    result: Result<Json, ImageRouteFailure>,
) -> Result<HealthProbeReply, HealthProbeError> {
    result
        .map(|body| json_reply(&body))
        .map_err(|error| status_failure(error.status, DispatchError::from(error)))
}

#[async_trait]
impl ImageGenerationProbeCall for Images {
    async fn generate(&self, mut call: ProbeCall) -> Result<HealthProbeReply, HealthProbeError> {
        let Some(Json::Text(prompt)) = call.parameters.shift_remove("prompt") else {
            return Err(unclassified(field_error("prompt", "text")));
        };
        let deployment = self.deployment(&call.parameters, call.api_key.as_ref())?;
        image_reply(
            self.calls
                .generate(deployment, &prompt, &call.parameters)
                .await
                .map(|response| response.body),
        )
    }
}

#[async_trait]
impl ImageEditProbeCall for Images {
    async fn edit(&self, call: ImageEditCall) -> Result<HealthProbeReply, HealthProbeError> {
        let deployment = self.deployment(&call.parameters, call.api_key.as_ref())?;
        let uploads = [ImageEditFile {
            content: call.image,
            name: None,
        }];
        let files = ImageEditFiles {
            image: Some(&uploads),
            mask: None,
        };
        let response = self
            .calls
            .edit(deployment, Some(call.prompt), files, &call.parameters)
            .await;
        image_reply(response.map(|result| result.body))
    }
}
