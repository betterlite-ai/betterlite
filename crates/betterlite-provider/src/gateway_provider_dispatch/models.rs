use betterlite_models::utf8_text::decode_replacing_invalid;
use betterlite_openai::edenai_chat::{self, CatalogReply};
use betterlite_openai::edenai_common::{EdenAiEnv, EdenAiError};
use betterlite_openai::openai_base_config::Headers;
use std::error::Error;

use betterlite_openai::vercel_ai_gateway::models::{models_url, parse_models};
use betterlite_openai::vercel_ai_gateway::models_error::ModelsError as VercelModelsError;

use super::context::DispatchSettings;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelsRequest {
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelsResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

// the HTTP client the listing runs on, injected so a test can record the request
pub trait ModelsTransport: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn get(&self, request: &ModelsRequest) -> Result<ModelsResponse, Self::Error>;
}

#[derive(Debug, thiserror::Error)]
pub enum ModelsError<E>
where
    E: Error + Send + Sync + 'static,
{
    #[error(transparent)]
    Reply(#[from] VercelModelsError),
    #[error(transparent)]
    Eden(#[from] EdenAiError),
    #[error("the models request failed: {source}")]
    Request {
        #[source]
        source: E,
    },
}

// VercelAIGatewayConfig.get_models: a GET to the passed base, else VERCEL_AI_GATEWAY_API_BASE, else the public default, with no Authorization header
pub fn get_models<T>(
    transport: &T,
    api_base: Option<&str>,
    settings: DispatchSettings<'_>,
) -> Result<Vec<String>, ModelsError<T::Error>>
where
    T: ModelsTransport,
{
    let environment = settings.vercel_environment();
    let request = ModelsRequest {
        url: models_url(api_base, &environment),
    };
    let response = transport
        .get(&request)
        .map_err(|source| ModelsError::Request { source })?;
    Ok(parse_models(response.status, &response.body)?)
}

pub fn edenai_models<T: ModelsTransport>(
    transport: &T,
    api_base: Option<&str>,
    settings: DispatchSettings<'_>,
) -> Result<Vec<String>, ModelsError<T::Error>> {
    let request = ModelsRequest {
        url: edenai_chat::models_url(api_base, &EdenAiEnv::from(settings)),
    };
    let reply = transport
        .get(&request)
        .map_err(|source| ModelsError::Request { source })?;
    Ok(edenai_chat::get_models(&CatalogReply {
        status: reply.status,
        headers: &Headers::new(),
        text: &decode_replacing_invalid(&reply.body),
    })?)
}
