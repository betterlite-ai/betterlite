use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::openai_base_config::CatalogCapabilities;

use crate::compatible_providers::Compatible;
use crate::openai_dispatch::OpenAi;
use crate::operation::{OperationError, OperationRequest, OperationResult, RequestKind};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Adapter;

mod chat;
mod embedding;
mod identity;
mod support;
mod tests;

impl Compatible {
    pub const EXTENDED_SLUGS: &'static [&'static str] = &[
        "maritalk",
        "nadir",
        "ovhcloud",
        "moonshot",
        "morph",
        "nebius",
        "novita",
        "nscale",
        "sail",
        "v0",
        "wandb",
        "zai",
        "meta_llama",
        "sambanova",
    ];

    // The slugs this module owns run here; every other compatible host keeps B038's Adapter path.
    pub(crate) fn prepare(
        self,
        request: &OperationRequest,
        deployment: &Deployment,
        catalog: &CatalogCapabilities,
    ) -> Result<PreparedRequest, OperationError> {
        if !Self::EXTENDED_SLUGS.contains(&<&'static str>::from(self.provider)) {
            return <Self as Adapter>::prepare(&self, request, deployment, catalog);
        }
        match request.kind() {
            RequestKind::Chat(chat) => {
                chat::prepare(self.provider, chat, deployment, catalog, false)
            }
            RequestKind::Stream(chat) => {
                chat::prepare(self.provider, chat, deployment, catalog, true)
            }
            RequestKind::Embedding(_) if embedding::handles(self.provider) => {
                embedding::prepare(self.provider, request, deployment, catalog)
            }
            RequestKind::Embedding(_) | RequestKind::Other => {
                <Self as Adapter>::prepare(&self, request, deployment, catalog)
            }
        }
    }

    pub(crate) async fn execute(
        &self,
        client: &ProxiedClient,
        prepared: &PreparedRequest,
        deployment: &Deployment,
    ) -> Result<Upstream, OperationError> {
        if Self::EXTENDED_SLUGS.contains(&<&'static str>::from(self.provider)) {
            return OpenAi.execute(client, prepared, deployment).await;
        }
        <Self as Adapter>::execute(self, client, prepared, deployment).await
    }

    pub(crate) fn decode(
        self,
        prepared: &PreparedRequest,
        upstream: Upstream,
    ) -> Result<OperationResult, OperationError> {
        if Self::EXTENDED_SLUGS.contains(&<&'static str>::from(self.provider)) {
            return OpenAi.decode(prepared, upstream);
        }
        <Self as Adapter>::decode(&self, prepared, upstream)
    }
}
