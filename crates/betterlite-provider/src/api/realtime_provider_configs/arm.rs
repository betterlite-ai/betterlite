use async_trait::async_trait;
use betterlite_core::api::realtime_contracts::config::{BaseRealtimeConfig, Environment};
use betterlite_core::api::realtime_contracts::error::HeaderMap;
use betterlite_core::api::realtime_contracts::events::{
    AudioTranscriptionUsage, RealtimeResponseTransformInput, RealtimeResponseTypedDict,
};
use betterlite_core::api::realtime_contracts::transport::RealtimeMessage;
use betterlite_core::api::vertex_chirp::config::VertexChirpRealtimeConfig;
use betterlite_models::decisions::Json;

use super::chirp::{ChirpBackends, ChirpSession};
use super::error::ProviderRealtimeError;
use super::gemini::GeminiLive;
use super::meta::MetaArm;

// LiteLLM returns one of four config classes for a realtime call, and each variant is one of them
pub enum RealtimeProviderConfig {
    Gemini(Box<GeminiLive>),
    VertexLive(Box<GeminiLive>),
    Chirp(Box<VertexChirpRealtimeConfig<ChirpBackends>>),
    Meta(Box<MetaArm>),
}

#[async_trait]
impl BaseRealtimeConfig for RealtimeProviderConfig {
    type Error = ProviderRealtimeError;
    // only Chirp opens its own backend; the other arms answer None and B2457 dials them
    type Backend = ChirpSession;

    fn validate_environment(
        &self,
        environment: &Environment<'_>,
    ) -> Result<HeaderMap, ProviderRealtimeError> {
        match self {
            Self::Gemini(config) | Self::VertexLive(config) => {
                Ok(config.validate_environment(environment)?)
            }
            Self::Chirp(config) => Ok(config.validate_environment(environment)?),
            Self::Meta(config) => Ok(config.validate_environment(environment)?),
        }
    }

    fn get_complete_url(
        &self,
        api_base: Option<&str>,
        model: &str,
        api_key: Option<&str>,
    ) -> String {
        match self {
            Self::Gemini(config) | Self::VertexLive(config) => {
                config.get_complete_url(api_base, model, api_key)
            }
            Self::Chirp(config) => config.get_complete_url(api_base, model, api_key),
            Self::Meta(config) => config.get_complete_url(api_base, model, api_key),
        }
    }

    fn transform_realtime_request(
        &self,
        message: &str,
        model: &str,
        session_configuration_request: Option<&str>,
    ) -> Result<Vec<RealtimeMessage>, ProviderRealtimeError> {
        match self {
            Self::Gemini(config) | Self::VertexLive(config) => Ok(
                config.transform_realtime_request(message, model, session_configuration_request)?
            ),
            Self::Chirp(config) => Ok(config.transform_realtime_request(
                message,
                model,
                session_configuration_request,
            )?),
            Self::Meta(config) => Ok(config.transform_realtime_request(
                message,
                model,
                session_configuration_request,
            )?),
        }
    }

    async fn pace_backend_send(&self, message: &[u8]) {
        match self {
            Self::Gemini(config) | Self::VertexLive(config) => {
                config.pace_backend_send(message).await;
            }
            Self::Chirp(config) => config.pace_backend_send(message).await,
            Self::Meta(config) => config.pace_backend_send(message).await,
        }
    }

    fn is_setup_message(&self, message: &Json) -> bool {
        match self {
            Self::Gemini(config) | Self::VertexLive(config) => config.is_setup_message(message),
            Self::Chirp(config) => config.is_setup_message(message),
            Self::Meta(config) => config.is_setup_message(message),
        }
    }

    fn is_content_message(&self, message: &Json) -> bool {
        match self {
            Self::Gemini(config) | Self::VertexLive(config) => config.is_content_message(message),
            Self::Chirp(config) => config.is_content_message(message),
            Self::Meta(config) => config.is_content_message(message),
        }
    }

    fn requires_session_configuration(&self) -> bool {
        match self {
            Self::Gemini(config) | Self::VertexLive(config) => {
                config.requires_session_configuration()
            }
            Self::Chirp(config) => config.requires_session_configuration(),
            Self::Meta(config) => config.requires_session_configuration(),
        }
    }

    fn session_configuration_request(&self, model: &str) -> Option<String> {
        match self {
            Self::Gemini(config) | Self::VertexLive(config) => {
                config.session_configuration_request(model)
            }
            Self::Chirp(config) => config.session_configuration_request(model),
            Self::Meta(config) => config.session_configuration_request(model),
        }
    }

    async fn open_backend(
        &self,
        url: &str,
        headers: &HeaderMap,
    ) -> Result<Option<Self::Backend>, ProviderRealtimeError> {
        match self {
            Self::Gemini(config) | Self::VertexLive(config) => {
                Ok(config.open_backend(url, headers).await?)
            }
            Self::Chirp(config) => Ok(config.open_backend(url, headers).await?),
            Self::Meta(config) => Ok(config.open_backend(url, headers).await?),
        }
    }

    fn session_created_event(
        &self,
        model: &str,
        logging_session_id: &str,
        session_configuration_request: Option<&str>,
    ) -> Option<Json> {
        match self {
            Self::Gemini(config) | Self::VertexLive(config) => config.session_created_event(
                model,
                logging_session_id,
                session_configuration_request,
            ),
            Self::Chirp(config) => config.session_created_event(
                model,
                logging_session_id,
                session_configuration_request,
            ),
            Self::Meta(config) => config.session_created_event(
                model,
                logging_session_id,
                session_configuration_request,
            ),
        }
    }

    fn session_close_usage(&self, model: &str) -> Option<AudioTranscriptionUsage> {
        match self {
            Self::Gemini(config) | Self::VertexLive(config) => config.session_close_usage(model),
            Self::Chirp(config) => config.session_close_usage(model),
            Self::Meta(config) => config.session_close_usage(model),
        }
    }

    fn transform_realtime_response(
        &self,
        message: &RealtimeMessage,
        model: &str,
        input: &RealtimeResponseTransformInput,
    ) -> Result<RealtimeResponseTypedDict, ProviderRealtimeError> {
        match self {
            Self::Gemini(config) | Self::VertexLive(config) => {
                Ok(config.transform_realtime_response(message, model, input)?)
            }
            Self::Chirp(config) => Ok(config.transform_realtime_response(message, model, input)?),
            Self::Meta(config) => Ok(config.transform_realtime_response(message, model, input)?),
        }
    }
}
