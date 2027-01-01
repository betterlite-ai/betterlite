use betterlite_models::utf8_text::decode_replacing_invalid;
use betterlite_openai::edenai_chat::{self, CatalogReply};
use betterlite_openai::edenai_common::{EdenAiEnv, EdenAiError};
use betterlite_openai::openai_base_config::Headers;
use std::error::Error;

use betterlite_openai::vercel_ai_gateway::models::{models_url, parse_models};
use betterlite_openai::vercel_ai_gateway::models_error::ModelsError as VercelModelsError;

use betterlite_openai::vercel_ai_gateway::VercelAiGatewayEnvironment;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::ExposeSecret;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelsRequest {
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelsResponse {
    pub status: u16,
    pub body: Vec<u8>,
    pub headers: Headers,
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
    #[error("the secret {name} could not be read")]
    Secret {
        name: &'static str,
        #[source]
        source: SecretLookupError,
    },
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

#[derive(Clone, Copy)]
pub enum ModelsCatalog {
    Vercel,
    EdenAi,
}

pub async fn resolve<E>(
    catalog: ModelsCatalog,
    api_base: Option<&str>,
    secrets: &LiveSecrets,
) -> Result<ModelsRequest, ModelsError<E>>
where
    E: Error + Send + Sync + 'static,
{
    let name = match catalog {
        ModelsCatalog::Vercel => "VERCEL_AI_GATEWAY_API_BASE",
        ModelsCatalog::EdenAi => "EDENAI_API_BASE",
    };
    let found;
    let base = if let Some(value) = api_base.filter(|value| !value.is_empty()) {
        Some(value)
    } else {
        found = secrets
            .secret_str(name)
            .await
            .map_err(|source| ModelsError::Secret { name, source })?;
        found.as_ref().map(ExposeSecret::expose_secret)
    };
    let url = match catalog {
        ModelsCatalog::Vercel => models_url(base, &VercelAiGatewayEnvironment::default()),
        ModelsCatalog::EdenAi => edenai_chat::models_url(base, &EdenAiEnv::default()),
    };
    Ok(ModelsRequest { url })
}

pub fn get_models<T>(
    transport: &T,
    catalog: ModelsCatalog,
    request: &ModelsRequest,
) -> Result<Vec<String>, ModelsError<T::Error>>
where
    T: ModelsTransport,
{
    let reply = transport
        .get(request)
        .map_err(|source| ModelsError::Request { source })?;
    match catalog {
        ModelsCatalog::Vercel => Ok(parse_models(reply.status, &reply.body)?),
        ModelsCatalog::EdenAi => Ok(edenai_chat::get_models(&CatalogReply {
            status: reply.status,
            headers: &reply.headers,
            text: &decode_replacing_invalid(&reply.body),
        })?),
    }
}
