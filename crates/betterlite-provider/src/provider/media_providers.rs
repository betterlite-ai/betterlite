use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::openai_base_config::CatalogCapabilities;

use crate::operation::{OperationError, OperationRequest, OperationResult, RequestKind};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Adapter;

mod fal_chat;
mod tests;

// The media family's slugs; only fal_ai has a chat arm in main.py, the others serve the image and video routes
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaProviders {
    FalAi,
    BlackForestLabs,
    Recraft,
    Topaz,
    Runwayml,
}

impl MediaProviders {
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::FalAi => "fal_ai",
            Self::BlackForestLabs => "black_forest_labs",
            Self::Recraft => "recraft",
            Self::Topaz => "topaz",
            Self::Runwayml => "runwayml",
        }
    }

    // main.py's last else raises LiteLLMUnknownProvider for a slug without a chat arm, so the error names the slug
    fn unavailable(self) -> OperationError {
        OperationError::UnavailableAdapter {
            provider: self.slug().to_owned(),
        }
    }
}

impl Adapter for MediaProviders {
    const NAME: &'static str = "media_providers";

    fn from_slug(slug: &str) -> Option<Self> {
        match slug {
            "fal_ai" => Some(Self::FalAi),
            "black_forest_labs" => Some(Self::BlackForestLabs),
            "recraft" => Some(Self::Recraft),
            "topaz" => Some(Self::Topaz),
            "runwayml" => Some(Self::Runwayml),
            _other => None,
        }
    }

    fn prepare(
        &self,
        request: &OperationRequest,
        deployment: &Deployment,
        _catalog: &CatalogCapabilities,
    ) -> Result<PreparedRequest, OperationError> {
        match self {
            Self::FalAi => fal_chat::prepare(request, deployment),
            Self::BlackForestLabs | Self::Recraft | Self::Topaz | Self::Runwayml => {
                Err(self.unavailable())
            }
        }
    }

    // _complete_fal_ai refuses a stream before it reads a key, so only a plain chat call resolves one
    async fn credentials<'call>(
        &'call self,
        request: &'call OperationRequest,
        deployment: &'call mut Deployment,
    ) -> Result<(), OperationError> {
        if *self == Self::FalAi && matches!(request.kind(), RequestKind::Chat(_)) {
            return fal_chat::credentials(deployment).await;
        }
        Ok(())
    }

    async fn execute(
        &self,
        client: &ProxiedClient,
        prepared: &PreparedRequest,
        _deployment: &Deployment,
    ) -> Result<Upstream, OperationError> {
        prepared.send(client).await
    }

    fn decode(
        &self,
        prepared: &PreparedRequest,
        upstream: Upstream,
    ) -> Result<OperationResult, OperationError> {
        match self {
            Self::FalAi => fal_chat::decode(prepared, upstream),
            Self::BlackForestLabs | Self::Recraft | Self::Topaz | Self::Runwayml => {
                Err(self.unavailable())
            }
        }
    }
}
