use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_config::loader::ConfigError;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::sections::vertex_image_identity_settings::VertexImageIdentitySettings;
use betterlite_config::sections::vertex_schema_shaping::Settings;
use betterlite_core::api::vertex_media_bindings::image_media::ImageMediaPort;
use betterlite_core::operation::image_edit::{ImageEditCall, ImageEditFiles, ImageEditResult};
use betterlite_core::operation::image_generation::{
    ImageGenerationCall, ImageGenerationResult, ImageRouteFailure,
};
use betterlite_models::decisions::Json;
use betterlite_openai::api::image_contracts::records::ImageParams;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::image_generation::reply::ImageGenerationReply;
use betterlite_openai::transcription::transport::TranscriptionTransport;
use betterlite_vertex::credential_sources::getters::VertexParams;
use betterlite_vertex::credential_sources::sdk::CredentialClock;
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::vertex_image_identity::settings::{
    ImageEnvironment, ImageIdentitySettings, ImageInstance, ImageModule, ImageSecrets,
};
use betterlite_vertex::vertex_image_identity::target::ImageTarget;
use indexmap::IndexMap;

use crate::vertex_media_dispatch::image::{Action, Image};

mod tests;

pub struct VertexImages<Transport> {
    pub identity: Result<ImageIdentitySettings, ConfigError>,
    pub shaping: Settings,
    pub cache: CredentialCache,
    pub transport: Transport,
    pub clock: Arc<dyn CredentialClock>,
}

#[must_use]
pub fn identity_settings(settings: &VertexImageIdentitySettings) -> ImageIdentitySettings {
    ImageIdentitySettings {
        instance: ImageInstance::default(),
        environment: ImageEnvironment {
            project: settings.environment.project.clone(),
            location: settings.environment.location.clone(),
            legacy_location: settings.environment.legacy_location.clone(),
            credentials: settings.environment.credentials.clone(),
            application_credentials: settings.environment.application_credentials.clone(),
        },
        module: ImageModule {
            project: settings.module.project.clone(),
            location: settings.module.location.clone(),
            credentials: settings.module.credentials.clone(),
        },
        secrets: ImageSecrets {
            project: settings.secrets.project.clone(),
            location: settings.secrets.location.clone(),
            legacy_location: settings.secrets.legacy_location.clone(),
            credentials: settings.secrets.credentials.clone(),
        },
    }
}

impl<Transport: TranscriptionTransport + Send + Sync + 'static> VertexImages<Transport> {
    fn image<'call>(
        &'call self,
        deployment: &'call ChatDeployment,
        credentials: Option<&'call ConfiguredCredentials>,
    ) -> Result<Image<'call>, ImageRouteFailure> {
        let identity = self.identity.as_ref().map_err(|error| {
            ImageRouteFailure::plain(500, Some("internal_server_error"), &error.to_string())
        })?;
        let Some(model) = deployment
            .litellm_model
            .strip_prefix("vertex_ai/")
            .or_else(|| deployment.litellm_model.strip_prefix("vertex_ai_beta/"))
        else {
            return Err(ImageRouteFailure::plain(
                500,
                Some("internal_server_error"),
                "the deployment is not a Vertex image model",
            ));
        };
        let target = ImageTarget {
            model,
            api_base: (!deployment.api_base.is_empty()).then_some(deployment.api_base.as_str()),
            params: VertexParams {
                project: deployment.vertex_project.as_deref(),
                ai_project: None,
                location: deployment.vertex_location.as_deref(),
                ai_location: None,
                credentials,
                ai_credentials: None,
            },
        };
        Ok(Image {
            target,
            identity,
            shaping: &self.shaping,
            timeout: deployment.timeout,
            created: now_seconds(self.clock.now()),
        })
    }

    async fn execute<'call>(
        &'call self,
        deployment: &'call ChatDeployment,
        credentials: Option<&'call ConfiguredCredentials>,
        action: Action<'call>,
        options: &ImageParams,
    ) -> Result<(ImageGenerationReply, Json), ImageRouteFailure> {
        self.image(deployment, credentials)?
            .execute(&self.transport, &self.cache, action, options)
            .await
            .map_err(|error| error.failure())
    }
}

fn now_seconds(now: SystemTime) -> i64 {
    now.duration_since(UNIX_EPOCH).map_or(0_i64, |elapsed| {
        i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
    })
}

#[async_trait]
impl<Transport: TranscriptionTransport + Send + Sync + 'static> ImageGenerationCall
    for VertexImages<Transport>
{
    async fn generate(
        &self,
        deployment: ChatDeployment,
        prompt: &str,
        optional_params: &IndexMap<String, Json>,
    ) -> Result<ImageGenerationResult, ImageRouteFailure> {
        let credentials = deployment
            .vertex_credentials
            .clone()
            .map(ConfiguredCredentials::Text);
        let litellm_params = Json::Object(optional_params.clone());
        let action = Action::Generate {
            prompt,
            litellm_params: Some(&litellm_params),
        };
        let (reply, body) = self
            .execute(&deployment, credentials.as_ref(), action, optional_params)
            .await?;
        Ok(ImageGenerationResult { reply, body })
    }
}

#[async_trait]
impl<Transport: TranscriptionTransport + Send + Sync + 'static> ImageEditCall
    for VertexImages<Transport>
{
    async fn edit(
        &self,
        deployment: ChatDeployment,
        prompt: Option<&str>,
        files: ImageEditFiles<'_>,
        options: &ImageParams,
    ) -> Result<ImageEditResult, ImageRouteFailure> {
        let Some(images) = files.image else {
            return Err(ImageRouteFailure::plain(
                500,
                Some("internal_server_error"),
                "aimage_edit() missing 1 required positional argument: 'image'",
            ));
        };
        let credentials = deployment
            .vertex_credentials
            .clone()
            .map(ConfiguredCredentials::Text);
        let action = Action::Edit {
            prompt,
            images,
            mask: files.mask.and_then(|masks| masks.first()),
        };
        let (reply, body) = self
            .execute(&deployment, credentials.as_ref(), action, options)
            .await?;
        Ok(ImageEditResult { reply, body })
    }
}

impl<Transport: TranscriptionTransport + Send + Sync + 'static> ImageMediaPort
    for VertexImages<Transport>
{
    fn handles(&self, deployment: &ChatDeployment) -> bool {
        deployment.litellm_model.starts_with("vertex_ai/")
            || deployment.litellm_model.starts_with("vertex_ai_beta/")
    }
}
