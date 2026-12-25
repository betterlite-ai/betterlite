use crate::compatible_providers_m_z;
use crate::openai_dispatch::OpenAi;
use crate::operation::{OperationError, OperationRequest, OperationResult, RequestKind};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Adapter;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_openai::openai_base_config::CatalogCapabilities;

pub mod auxiliary;
pub mod bytez;
mod bytez_reply;
mod chat;
pub(crate) mod credentials;
pub mod dispatch;
pub mod error;
mod execution;
pub mod fim;
mod gdc;
mod parameters;
mod reply;
mod selection;
pub(crate) mod tests;
mod wire;

use self::execution::cometapi_embedding;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Compatible {
    pub provider: ProviderId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompatibleRequest {
    pub provider: ProviderId,
}

pub struct CompatibleResult {
    pub provider: ProviderId,
    pub result: Box<OperationResult>,
}

#[derive(Debug, Clone)]
pub struct CompatiblePrepared {
    provider: ProviderId,
    inner: Box<PreparedRequest>,
}

// B039 can override this trait default with an inherent EXTENDED_SLUGS constant in its own module.
pub trait AdditionalProviders {
    const EXTENDED_SLUGS: &'static [&'static str] = &[];
}
impl AdditionalProviders for Compatible {}

const NATIVE_SLUGS: &[&str] = &[
    "aiml",
    "baseten",
    "bytez",
    "cerebras",
    "clarifai",
    "cometapi",
    "compactifai",
    "datarobot",
    "deepinfra",
    "deepseek",
    "empower",
    "featherless_ai",
    "friendliai",
    "galadriel",
    "gdc",
    "github",
    "gradient_ai",
    "heroku",
    "hyperbolic",
    "inception",
    "lambda_ai",
    "text-completion-inception",
];

impl Adapter for Compatible {
    const NAME: &'static str = "compatible";

    fn from_slug(slug: &str) -> Option<Self> {
        let provider = slug.parse::<ProviderId>().ok()?;
        let registry = JSONProviderRegistry::load();
        let supported = NATIVE_SLUGS.contains(&slug)
            || slug == "openai_like"
            || registry.exists(slug)
            || Self::EXTENDED_SLUGS.contains(&slug);
        supported.then_some(Self { provider })
    }

    fn prepare(
        &self,
        request: &OperationRequest,
        deployment: &Deployment,
        catalog: &CatalogCapabilities,
    ) -> Result<PreparedRequest, OperationError> {
        if Self::EXTENDED_SLUGS.contains(&<&'static str>::from(self.provider))
            && let Some(prepared) =
                compatible_providers_m_z::prepare(self.provider, request, deployment, catalog)?
        {
            return Ok(prepared);
        }
        let effective = execution::effective_deployment(*self, deployment)?;
        let mut inner = match request.kind() {
            RequestKind::Embedding(embedding) if self.provider == ProviderId::Cometapi => {
                cometapi_embedding(embedding, &effective)?
            }
            RequestKind::Chat(_) | RequestKind::Stream(_)
                if self.provider == ProviderId::OpenaiLike =>
            {
                return Err(OperationError::UnknownProvider {
                    provider: self.provider.to_string(),
                });
            }
            RequestKind::Chat(chat) | RequestKind::Stream(chat) => {
                chat::prepare(self.provider, chat, &effective, catalog)?
            }
            RequestKind::Embedding(_) => OpenAi.prepare(request, &effective, catalog)?,
            RequestKind::Other => {
                return Err(OperationError::UnsupportedOperation {
                    provider: self.provider.to_string(),
                    operation: String::from("operation"),
                });
            }
        };
        if let PreparedRequest::Embedding(embedding) = &mut inner
            && let Some(value) = embedding.http.headers.get_mut("authorization")
        {
            value.set_sensitive(true);
        }
        Ok(PreparedRequest::Compatible(CompatiblePrepared {
            provider: self.provider,
            inner: Box::new(inner),
        }))
    }

    // GDC, Bytez, CometAPI, Compactifai and the m_z hosts with their own main.py arm read their provider variables here; with no gateway runtime nothing is read
    async fn credentials<'call>(
        &'call self,
        request: &'call OperationRequest,
        deployment: &'call mut Deployment,
    ) -> Result<(), OperationError> {
        credentials::stage(self.provider, request, deployment).await?;
        compatible_providers_m_z::credentials::update_endpoint(self.provider, request, deployment)
    }

    async fn execute(
        &self,
        client: &ProxiedClient,
        prepared: &PreparedRequest,
        deployment: &Deployment,
    ) -> Result<Upstream, OperationError> {
        if Self::EXTENDED_SLUGS.contains(&<&'static str>::from(self.provider))
            && compatible_providers_m_z::owns(prepared)
        {
            return OpenAi.execute(client, prepared, deployment).await;
        }
        let inner = compatible_prepared(prepared, self.provider)?;
        OpenAi.execute(client, inner, deployment).await
    }

    fn decode(
        &self,
        prepared: &PreparedRequest,
        upstream: Upstream,
    ) -> Result<OperationResult, OperationError> {
        if Self::EXTENDED_SLUGS.contains(&<&'static str>::from(self.provider))
            && compatible_providers_m_z::owns(prepared)
        {
            return OpenAi.decode(prepared, upstream);
        }
        let inner = compatible_prepared(prepared, self.provider)?;
        reply::decode(self.provider, inner, upstream)
    }
}

fn compatible_prepared(
    prepared: &PreparedRequest,
    provider: ProviderId,
) -> Result<&PreparedRequest, OperationError> {
    let PreparedRequest::Compatible(inner) = prepared else {
        return Err(OperationError::UnsupportedOperation {
            provider: provider.to_string(),
            operation: String::from("prepared request"),
        });
    };
    if inner.provider != provider {
        return Err(OperationError::UnsupportedOperation {
            provider: provider.to_string(),
            operation: String::from("prepared provider"),
        });
    }
    Ok(&inner.inner)
}
