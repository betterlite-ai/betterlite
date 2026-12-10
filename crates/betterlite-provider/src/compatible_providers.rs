use crate::openai_dispatch::OpenAi;
use crate::operation::{OperationError, OperationRequest, OperationResult, RequestKind};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Adapter;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_openai::openai_base_config::CatalogCapabilities;

mod execution;
mod tests;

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

pub struct CompatiblePrepared {
    provider: ProviderId,
    inner: Box<PreparedRequest>,
}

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
            || betterlite_core::compatible_providers_m_z::from_slug(slug).is_some();
        supported.then_some(Self { provider })
    }

    fn prepare(
        &self,
        request: &OperationRequest,
        deployment: &Deployment,
        catalog: &CatalogCapabilities,
    ) -> Result<PreparedRequest, OperationError> {
        let effective = self.effective_deployment(deployment)?;
        match request.kind() {
            RequestKind::Embedding(embedding) if self.provider == ProviderId::Cometapi => {
                let inner = cometapi_embedding(embedding, &effective)?;
                Ok(PreparedRequest::Compatible(CompatiblePrepared {
                    provider: self.provider,
                    inner: Box::new(inner),
                }))
            }
            RequestKind::Chat(_) | RequestKind::Stream(_) | RequestKind::Embedding(_) => {
                let inner = OpenAi.prepare(request, &effective, catalog)?;
                Ok(PreparedRequest::Compatible(CompatiblePrepared {
                    provider: self.provider,
                    inner: Box::new(inner),
                }))
            }
            RequestKind::Other => Err(unsupported(self.provider, "operation")),
        }
    }

    async fn execute(
        &self,
        client: &ProxiedClient,
        prepared: &PreparedRequest,
        deployment: &Deployment,
    ) -> Result<Upstream, OperationError> {
        let inner = compatible_prepared(prepared, self.provider)?;
        OpenAi.execute(client, inner, deployment).await
    }

    fn decode(
        &self,
        prepared: &PreparedRequest,
        upstream: Upstream,
    ) -> Result<OperationResult, OperationError> {
        let inner = compatible_prepared(prepared, self.provider)?;
        OpenAi.decode(inner, upstream)
    }
}

impl Compatible {
    fn effective_deployment(&self, deployment: &Deployment) -> Result<Deployment, OperationError> {
        execution::effective_deployment(self, deployment)
    }
}

fn compatible_prepared(
    prepared: &PreparedRequest,
    provider: ProviderId,
) -> Result<&PreparedRequest, OperationError> {
    let PreparedRequest::Compatible(inner) = prepared else {
        return Err(unsupported(provider, "prepared request"));
    };
    if inner.provider != provider {
        return Err(unsupported(provider, "prepared provider"));
    }
    Ok(&inner.inner)
}

fn unsupported(provider: ProviderId, operation: &str) -> OperationError {
    OperationError::UnsupportedOperation {
        provider: provider.to_string(),
        operation: operation.to_owned(),
    }
}
